//! Moderation: what administrators see of everyone's content and change
//! about it. Every change is recorded in the audit log, in the transaction
//! that makes it.

use std::future::Future;

use blueprint_query::audit::{AuditEntry, AuditFilter, Reason};
use blueprint_query::{Page, PageRequest, Period, SearchText, Sort};
use board_domain::{Content, Title};

use crate::commands::{BoardEventFactory, MemberAccess};
use crate::queries::{CommentSort, PostSort};
use crate::{AppError, InfraError};

/// A post as administrators see it, hidden and deleted ones included.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModeratedPost {
    pub id: String,
    pub author_id: String,
    /// As in [`crate::queries::PostView`].
    pub author_nickname: Option<String>,
    pub title: String,
    pub created_at_ms: i64,
    pub hidden_at_ms: Option<i64>,
    pub deleted_at_ms: Option<i64>,
    /// Members' reports no administrator has dealt with; none once deleted.
    pub open_reports: u64,
}

/// One post with what lists leave out.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModeratedPostDetail {
    pub post: ModeratedPost,
    pub content: String,
    /// How many of the open reports give each reason, most first.
    pub report_reasons: Vec<(String, u64)>,
}

/// A deleted post counts as deleted even if also hidden.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PostStatus {
    Visible,
    Hidden,
    Deleted,
}

impl PostStatus {
    pub const ALL: [Self; 3] = [Self::Visible, Self::Hidden, Self::Deleted];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Visible => "visible",
            Self::Hidden => "hidden",
            Self::Deleted => "deleted",
        }
    }
}

/// Which posts to list; a field that is `None` matches all.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PostFilter {
    pub status: Option<PostStatus>,
    pub author_id: Option<String>,
    /// Only posts with open reports, deleted ones left out.
    pub reported: bool,
    /// Part of the title.
    pub title: Option<SearchText>,
    /// When the post was written.
    pub period: Period,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PostChange {
    /// Replaces the author's words; the post stays theirs.
    Edit {
        title: Title,
        content: Content,
    },
    /// Also settles the open reports, of a post already hidden too.
    Hide(Reason),
    /// Also settles the open reports; a visible post stays as it is.
    Unhide(Reason),
    /// Settles the open reports and shows the post again if they hid it.
    /// Without open reports nothing changes.
    DismissReports(Reason),
    Delete,
}

impl PostChange {
    /// Its name in the audit log.
    pub fn action(&self) -> &'static str {
        match self {
            Self::Edit { .. } => "post.edit",
            Self::Hide(_) => "post.hide",
            Self::Unhide(_) => "post.unhide",
            Self::DismissReports(_) => "post.dismiss_reports",
            Self::Delete => "post.delete",
        }
    }
}

/// A comment as administrators see it, also a deleted one or one of a
/// hidden or deleted post.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModeratedComment {
    pub id: String,
    pub post_id: String,
    pub author_id: String,
    /// As in [`crate::queries::PostView`].
    pub author_nickname: Option<String>,
    pub body: String,
    pub created_at_ms: i64,
    pub deleted_at_ms: Option<i64>,
}

/// The comment's own state, whatever happened to its post.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CommentStatus {
    Visible,
    Deleted,
}

impl CommentStatus {
    pub const ALL: [Self; 2] = [Self::Visible, Self::Deleted];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Visible => "visible",
            Self::Deleted => "deleted",
        }
    }
}

/// Which comments to list; a field that is `None` matches all.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CommentFilter {
    pub status: Option<CommentStatus>,
    pub post_id: Option<String>,
    pub author_id: Option<String>,
    /// Part of the comment.
    pub body: Option<SearchText>,
    /// When the comment was written.
    pub period: Period,
}

/// Reads see hidden and deleted rows too.
pub trait ModerationStore: Send + Sync + 'static {
    fn post(
        &self,
        id: &str,
    ) -> impl Future<Output = Result<Option<ModeratedPostDetail>, InfraError>> + Send;
    fn posts(
        &self,
        filter: &PostFilter,
        page: &PageRequest,
        sort: Sort<PostSort>,
    ) -> impl Future<Output = Result<Page<ModeratedPost>, InfraError>> + Send;
    /// Makes the change with its audit entry and `events.post_changed` in one
    /// transaction; nothing is written when there is nothing to
    /// change. False when the post is missing or deleted.
    fn change_post<F: BoardEventFactory>(
        &self,
        actor_id: &str,
        id: &str,
        change: &PostChange,
        events: &F,
    ) -> impl Future<Output = Result<bool, InfraError>> + Send;
    fn comments(
        &self,
        filter: &CommentFilter,
        page: &PageRequest,
        sort: Sort<CommentSort>,
    ) -> impl Future<Output = Result<Page<ModeratedComment>, InfraError>> + Send;
    /// Deletes the comment and writes the audit entry in one transaction.
    /// False when the comment is missing or deleted.
    fn delete_comment(
        &self,
        actor_id: &str,
        id: &str,
    ) -> impl Future<Output = Result<bool, InfraError>> + Send;
    fn audit(
        &self,
        filter: &AuditFilter,
        page: &PageRequest,
    ) -> impl Future<Output = Result<Page<AuditEntry>, InfraError>> + Send;
}

/// Callers must have checked the admin role; an admin who withdrew or was
/// suspended is refused here, before anything is looked up.
pub struct Moderation<S, F, M> {
    store: S,
    events: F,
    members: M,
}

impl<S: ModerationStore, F: BoardEventFactory, M: MemberAccess> Moderation<S, F, M> {
    pub fn new(store: S, events: F, members: M) -> Self {
        Self {
            store,
            events,
            members,
        }
    }

    async fn ensure_active(&self, admin_id: &str) -> Result<(), AppError> {
        if self.members.is_active(admin_id).await? {
            Ok(())
        } else {
            Err(AppError::Forbidden)
        }
    }

    pub async fn post(&self, admin_id: &str, id: &str) -> Result<ModeratedPostDetail, AppError> {
        self.ensure_active(admin_id).await?;
        self.store.post(id).await?.ok_or(AppError::NotFound)
    }

    pub async fn posts(
        &self,
        admin_id: &str,
        filter: &PostFilter,
        page: &PageRequest,
        sort: Sort<PostSort>,
    ) -> Result<Page<ModeratedPost>, AppError> {
        self.ensure_active(admin_id).await?;
        Ok(self.store.posts(filter, page, sort).await?)
    }

    pub async fn change_post(
        &self,
        admin_id: &str,
        id: &str,
        change: &PostChange,
    ) -> Result<(), AppError> {
        self.ensure_active(admin_id).await?;
        let found = self
            .store
            .change_post(admin_id, id, change, &self.events)
            .await?;
        found.then_some(()).ok_or(AppError::NotFound)
    }

    pub async fn comments(
        &self,
        admin_id: &str,
        filter: &CommentFilter,
        page: &PageRequest,
        sort: Sort<CommentSort>,
    ) -> Result<Page<ModeratedComment>, AppError> {
        self.ensure_active(admin_id).await?;
        Ok(self.store.comments(filter, page, sort).await?)
    }

    pub async fn delete_comment(&self, admin_id: &str, id: &str) -> Result<(), AppError> {
        self.ensure_active(admin_id).await?;
        let found = self.store.delete_comment(admin_id, id).await?;
        found.then_some(()).ok_or(AppError::NotFound)
    }

    pub async fn audit(
        &self,
        admin_id: &str,
        filter: &AuditFilter,
        page: &PageRequest,
    ) -> Result<Page<AuditEntry>, AppError> {
        self.ensure_active(admin_id).await?;
        Ok(self.store.audit(filter, page).await?)
    }
}
