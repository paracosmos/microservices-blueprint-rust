//! Members' reports of posts. Enough open reports, each from another member,
//! hide a post until an administrator decides ([`crate::moderation`]).

use std::future::Future;
use std::num::NonZeroU64;

use board_domain::ReportReason;

use crate::AppError;
use crate::commands::{BoardEventFactory, MAX_POST_ID, MemberAccess};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReportOutcome {
    /// Reported now or before.
    Reported,
    /// The reporter wrote the post.
    OwnPost,
    /// No post everyone sees.
    NotFound,
}

pub trait ReportStore: Send + Sync + 'static {
    /// Keeps the member's first report of a visible post. The report that
    /// makes `hide_threshold` open ones hides the post and writes
    /// `events.post_changed`, all in one transaction. [`AppError::Busy`]
    /// when the post row stays locked past the wait limit.
    fn report<F: BoardEventFactory>(
        &self,
        post_id: &str,
        reporter_id: &str,
        reason: ReportReason,
        hide_threshold: NonZeroU64,
        events: &F,
    ) -> impl Future<Output = Result<ReportOutcome, AppError>> + Send;
    /// Removes every report of a purged member; a post they hid stays
    /// hidden. Returns how many it removed.
    fn forget_member(&self, user_id: &str) -> impl Future<Output = Result<u64, AppError>> + Send;
}

pub struct Reports<S, F, M> {
    store: S,
    events: F,
    members: M,
    hide_threshold: NonZeroU64,
}

impl<S: ReportStore, F: BoardEventFactory, M: MemberAccess> Reports<S, F, M> {
    pub fn new(store: S, events: F, members: M, hide_threshold: NonZeroU64) -> Self {
        Self {
            store,
            events,
            members,
            hide_threshold,
        }
    }

    /// Reporting a post again changes nothing.
    pub async fn report_post(
        &self,
        post_id: &str,
        user_id: &str,
        reason: &str,
    ) -> Result<(), AppError> {
        let reason = ReportReason::parse(reason)?;
        if post_id.len() > MAX_POST_ID {
            return Err(AppError::NotFound);
        }
        if !self.members.is_active(user_id).await? {
            return Err(AppError::Forbidden);
        }
        let outcome = self
            .store
            .report(post_id, user_id, reason, self.hide_threshold, &self.events)
            .await?;
        match outcome {
            ReportOutcome::Reported => Ok(()),
            ReportOutcome::OwnPost => Err(AppError::Forbidden),
            ReportOutcome::NotFound => Err(AppError::NotFound),
        }
    }
}
