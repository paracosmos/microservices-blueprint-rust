//! The author copy: a replica of each member's public profile (nickname,
//! photo and status), kept from user's member events (event-carried state
//! transfer) and eventually consistent. The query side joins it into post
//! and comment views; nothing on the command side reads it. A snapshot not
//! newer than the stored one is ignored.

use std::future::Future;

use crate::commands::LikeStore;
use crate::reports::ReportStore;
use crate::{AppError, InfraError};

/// Longest nickname user accepts, and the width of the stored column.
pub const MAX_NICKNAME: usize = 50;

/// Longest photo address user keeps, and the width of the stored column.
pub const MAX_AVATAR_URL: usize = 2048;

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
    /// Only an active member has one.
    pub avatar_url: Option<String>,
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
}

pub struct AuthorService<P, L, R> {
    profiles: P,
    likes: L,
    reports: R,
}

impl<P: AuthorProfiles, L: LikeStore, R: ReportStore> AuthorService<P, L, R> {
    pub fn new(profiles: P, likes: L, reports: R) -> Self {
        Self {
            profiles,
            likes,
            reports,
        }
    }

    /// Applies a member event and drops a purged member's likes and reports. Only a
    /// deleted member has no nickname, and the nickname and the photo's address fit
    /// their columns.
    pub async fn apply(&self, snapshot: AuthorSnapshot) -> Result<bool, AppError> {
        let consistent = snapshot.nickname.is_some() != (snapshot.status == AuthorStatus::Deleted);
        let fits = snapshot
            .nickname
            .as_deref()
            .is_none_or(|n| n.chars().count() <= MAX_NICKNAME)
            && snapshot
                .avatar_url
                .as_deref()
                .is_none_or(|url| url.chars().count() <= MAX_AVATAR_URL);
        if !consistent || !fits || snapshot.version < 1 {
            return Err(AppError::InvalidEvent(format!(
                "inconsistent member snapshot for {}",
                snapshot.user_id
            )));
        }
        let stored = self.profiles.apply(&snapshot).await?;
        // On every delivery, not only the first: a failed cleanup is retried with the same event.
        if snapshot.status == AuthorStatus::Deleted {
            self.likes.forget_member(&snapshot.user_id).await?;
            self.reports.forget_member(&snapshot.user_id).await?;
        }
        Ok(stored)
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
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
    }

    /// Records whose likes were dropped.
    #[derive(Default)]
    struct Likes(Mutex<Vec<String>>);

    impl LikeStore for Likes {
        async fn like(&self, _: &str, _: &str) -> Result<crate::commands::LikeOutcome, AppError> {
            unreachable!()
        }

        async fn unlike(&self, _: &str, _: &str) -> Result<crate::commands::LikeOutcome, AppError> {
            unreachable!()
        }

        async fn forget_member(&self, user_id: &str) -> Result<u64, AppError> {
            self.0.lock().unwrap().push(user_id.to_string());
            Ok(0)
        }
    }

    /// Records whose reports were dropped.
    #[derive(Default)]
    struct Reports(Mutex<Vec<String>>);

    impl ReportStore for Reports {
        async fn report<F: crate::commands::BoardEventFactory>(
            &self,
            _: &str,
            _: &str,
            _: board_domain::ReportReason,
            _: std::num::NonZeroU64,
            _: &F,
        ) -> Result<crate::reports::ReportOutcome, AppError> {
            unreachable!()
        }

        async fn forget_member(&self, user_id: &str) -> Result<u64, AppError> {
            self.0.lock().unwrap().push(user_id.to_string());
            Ok(0)
        }
    }

    fn service() -> AuthorService<Copies, Likes, Reports> {
        AuthorService::new(Copies::default(), Likes::default(), Reports::default())
    }

    impl Copies {
        /// The nickname shown for `id`: active members only.
        fn shown(&self, id: &str) -> Option<String> {
            let rows = self.0.lock().unwrap();
            let s = rows.get(id)?;
            if s.status == AuthorStatus::Active {
                s.nickname.clone()
            } else {
                None
            }
        }
    }

    fn snap(nickname: Option<&str>, status: AuthorStatus, version: i64) -> AuthorSnapshot {
        AuthorSnapshot {
            user_id: "u1".into(),
            nickname: nickname.map(str::to_string),
            avatar_url: None,
            status,
            version,
        }
    }

    #[tokio::test]
    async fn the_newest_snapshot_wins_whatever_the_arrival_order() {
        // given
        let svc = service();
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
        assert_eq!(svc.profiles.shown("u1").as_deref(), Some("lee"));
        assert_eq!(svc.profiles.0.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn withdrawn_and_deleted_members_have_no_name_and_bad_snapshots_are_refused() {
        // given
        let svc = service();
        svc.apply(snap(Some("kim"), AuthorStatus::Active, 1))
            .await
            .unwrap();
        // when
        svc.apply(snap(Some("kim"), AuthorStatus::Withdrawn, 2))
            .await
            .unwrap();
        // then
        assert!(svc.profiles.shown("u1").is_none());
        svc.apply(snap(None, AuthorStatus::Deleted, 3))
            .await
            .unwrap();
        assert!(svc.profiles.shown("u1").is_none());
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
        let mut photo = snap(Some("kim"), AuthorStatus::Active, 4);
        photo.avatar_url = Some("u".repeat(MAX_AVATAR_URL + 1));
        assert!(svc.apply(photo).await.is_err());
    }

    #[tokio::test]
    async fn a_purged_member_loses_its_likes_and_reports_on_every_delivery() {
        // given
        let svc = service();
        svc.apply(snap(Some("kim"), AuthorStatus::Withdrawn, 1))
            .await
            .unwrap();
        // when
        svc.apply(snap(None, AuthorStatus::Deleted, 2))
            .await
            .unwrap();
        let again = svc
            .apply(snap(None, AuthorStatus::Deleted, 2))
            .await
            .unwrap();
        // then
        assert!(!again);
        assert_eq!(*svc.likes.0.lock().unwrap(), ["u1", "u1"]);
        assert_eq!(*svc.reports.0.lock().unwrap(), ["u1", "u1"]);
    }
}
