//! The revocation list contract between the service that owns members (writer)
//! and every other service (reader): a member who withdrew or was
//! suspended is revoked while the key [`key`] exists in Redis.

/// Prefix of a revoked member's key; the member id follows.
pub const KEY_PREFIX: &str = "auth:deny:";

/// Kept on top of the access token lifetime: covers the edge's JWT clock
/// skew (Envoy's default is 60 s) and a refresh in flight at the revocation.
pub const TTL_MARGIN_SECS: u64 = 120;

/// The Redis key of a revoked member.
pub fn key(member_id: &str) -> String {
    format!("{KEY_PREFIX}{member_id}")
}

/// How long a revoked member stays listed for a given access token lifetime.
pub fn ttl_secs(access_ttl_secs: u64) -> u64 {
    access_ttl_secs + TTL_MARGIN_SECS
}

/// Prefix of the lock that serializes one member's withdrawal, restore,
/// recovery, password reset and administrators' changes.
pub const LOCK_PREFIX: &str = "auth:member-lock:";

/// A held lock expires after this, so a crashed holder frees it; it outlasts
/// the 30 s wait for a database connection.
pub const LOCK_TTL_SECS: u64 = 60;

/// The Redis key of a member's account lock.
pub fn lock_key(member_id: &str) -> String {
    format!("{LOCK_PREFIX}{member_id}")
}

/// Prefix of the marker that keeps a member from adding a way to sign in
/// right after a password reset; the member id follows.
pub const RESET_HOLD_PREFIX: &str = "auth:reset-hold:";

/// The Redis key of a member's hold. It lives for [`ttl_secs`], so no access
/// token issued before the reset outlasts it.
pub fn reset_hold_key(member_id: &str) -> String {
    format!("{RESET_HOLD_PREFIX}{member_id}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_key_is_the_prefix_and_the_id_and_the_ttl_outlives_the_token() {
        assert_eq!(key("m1"), "auth:deny:m1");
        assert_eq!(ttl_secs(900), 1020);
        assert_eq!(lock_key("m1"), "auth:member-lock:m1");
        assert_eq!(reset_hold_key("m1"), "auth:reset-hold:m1");
    }
}
