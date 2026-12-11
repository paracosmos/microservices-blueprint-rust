//! Read model of post and comment authors: a copy of each member's public
//! profile, kept from user's member events and eventually consistent.
//! A snapshot not newer than the stored one is ignored.

use std::collections::HashMap;
use std::future::Future;

use crate::{AppError, InfraError};

/// Longest nickname user accepts, and the width of the stored column.
pub const MAX_NICKNAME: usize = 50;

/// Where the member is in its life cycle, as user last reported it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuthorStatus {
    Active,
    Withdrawn,
    Deleted,
}

/// One member's public profile as user published it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuthorSnapshot {
    pub user_id: String,
    /// `None` only for a deleted member.
    pub nickname: Option<String>,
    pub status: AuthorStatus,
    pub version: i64,
}

/// The stored copy.
pub trait AuthorProfiles: Send + Sync + 'static {
    /// Stores `snapshot` unless the stored one has the same or a higher
    /// version. Returns whether it was stored.
    fn apply(
        &self,
        snapshot: &AuthorSnapshot,
    ) -> impl Future<Output = Result<bool, InfraError>> + Send;
    /// Nicknames of the active members among `user_ids`. Withdrawn,
    /// deleted and not yet known members are left out.
    fn nicknames(
        &self,
        user_ids: &[String],
    ) -> impl Future<Output = Result<HashMap<String, String>, InfraError>> + Send;
}

pub struct AuthorService<P> {
    profiles: P,
}

impl<P: AuthorProfiles> AuthorService<P> {
    pub fn new(profiles: P) -> Self {
        Self { profiles }
    }

    /// Applies a member event. Only a deleted member has no nickname, and a
    /// nickname has at most [`MAX_NICKNAME`] characters.
    pub async fn apply(&self, snapshot: AuthorSnapshot) -> Result<bool, AppError> {
        let consistent = snapshot.nickname.is_some() != (snapshot.status == AuthorStatus::Deleted);
        let fits = snapshot
            .nickname
            .as_deref()
            .is_none_or(|n| n.chars().count() <= MAX_NICKNAME);
        if !consistent || !fits || snapshot.version < 1 {
            return Err(AppError::InvalidEvent(format!(
                "inconsistent member snapshot for {}",
                snapshot.user_id
            )));
        }
        Ok(self.profiles.apply(&snapshot).await?)
    }

    /// Display names for `user_ids`; an author without one is shown by the
    /// client as unknown.
    pub async fn nicknames<'a>(
        &self,
        user_ids: impl IntoIterator<Item = &'a str>,
    ) -> Result<HashMap<String, String>, AppError> {
        let mut ids: Vec<String> = user_ids.into_iter().map(str::to_string).collect();
        ids.sort_unstable();
        ids.dedup();
        if ids.is_empty() {
            return Ok(HashMap::new());
        }
        Ok(self.profiles.nicknames(&ids).await?)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use super::*;

    #[derive(Default)]
    struct Copies(Mutex<HashMap<String, AuthorSnapshot>>);

    impl AuthorProfiles for Copies {
        async fn apply(&self, s: &AuthorSnapshot) -> Result<bool, InfraError> {
            let mut rows = self.0.lock().unwrap();
            if rows
                .get(&s.user_id)
                .is_some_and(|old| old.version >= s.version)
            {
                return Ok(false);
            }
            rows.insert(s.user_id.clone(), s.clone());
            Ok(true)
        }
        async fn nicknames(&self, ids: &[String]) -> Result<HashMap<String, String>, InfraError> {
            let rows = self.0.lock().unwrap();
            Ok(ids
                .iter()
                .filter_map(|id| rows.get(id))
                .filter(|s| s.status == AuthorStatus::Active)
                .filter_map(|s| Some((s.user_id.clone(), s.nickname.clone()?)))
                .collect())
        }
    }

    fn snap(nickname: Option<&str>, status: AuthorStatus, version: i64) -> AuthorSnapshot {
        AuthorSnapshot {
            user_id: "u1".into(),
            nickname: nickname.map(str::to_string),
            status,
            version,
        }
    }

    #[tokio::test]
    async fn the_newest_snapshot_wins_whatever_the_arrival_order() {
        // given
        let svc = AuthorService::new(Copies::default());
        // when
        svc.apply(snap(Some("lee"), AuthorStatus::Active, 2))
            .await
            .unwrap();
        let stale = svc
            .apply(snap(Some("kim"), AuthorStatus::Active, 1))
            .await
            .unwrap();
        let again = svc
            .apply(snap(Some("lee"), AuthorStatus::Active, 2))
            .await
            .unwrap();
        // then
        assert!(!stale && !again);
        let names = svc.nicknames(["u1", "u1", "u2"]).await.unwrap();
        assert_eq!(names.get("u1").map(String::as_str), Some("lee"));
        assert_eq!(names.len(), 1);
    }

    #[tokio::test]
    async fn withdrawn_and_deleted_members_have_no_name_and_bad_snapshots_are_refused() {
        // given
        let svc = AuthorService::new(Copies::default());
        svc.apply(snap(Some("kim"), AuthorStatus::Active, 1))
            .await
            .unwrap();
        // when
        svc.apply(snap(Some("kim"), AuthorStatus::Withdrawn, 2))
            .await
            .unwrap();
        // then
        assert!(svc.nicknames(["u1"]).await.unwrap().is_empty());
        svc.apply(snap(None, AuthorStatus::Deleted, 3))
            .await
            .unwrap();
        assert!(svc.nicknames(["u1"]).await.unwrap().is_empty());
        assert!(
            svc.apply(snap(None, AuthorStatus::Active, 4))
                .await
                .is_err()
        );
        assert!(
            svc.apply(snap(Some("x"), AuthorStatus::Deleted, 4))
                .await
                .is_err()
        );
        let long = "가".repeat(MAX_NICKNAME + 1);
        assert!(
            svc.apply(snap(Some(&long), AuthorStatus::Active, 4))
                .await
                .is_err()
        );
        assert!(svc.nicknames(std::iter::empty()).await.unwrap().is_empty());
    }
}
