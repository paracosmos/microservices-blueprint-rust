//! board application layer: use cases and ports.
//!
//! Events use the Transactional Outbox pattern: a new comment and its
//! "comment created" event are written in one database transaction, and a
//! relay publishes the event afterwards. Publishing straight to the broker
//! after commit (what the original project does) loses the event if the
//! process dies in between.

use std::future::Future;

use board_domain::{Comment, CommentBody, Content, DomainError, Post, Title};

#[derive(Debug, thiserror::Error)]
pub enum AppError {
    #[error(transparent)]
    Invalid(#[from] DomainError),
    #[error("invalid query: {0}")]
    InvalidQuery(String),
    #[error("not found")]
    NotFound,
    #[error("forbidden")]
    Forbidden,
    /// A dependency (user over gRPC) did not answer.
    #[error("unavailable: {0}")]
    Unavailable(String),
    #[error("infrastructure: {0}")]
    Infra(String),
}

#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub struct InfraError(pub String);

impl From<InfraError> for AppError {
    fn from(e: InfraError) -> Self {
        AppError::Infra(e.0)
    }
}

/// Post listing filter. `from_ms`/`to_ms` bound `created_at`
/// (inclusive start, exclusive end), the date-range convention of the
/// original project.
#[derive(Debug, Clone, Default)]
pub struct PostQuery {
    pub page: u64,
    pub size: u64,
    pub from_ms: Option<i64>,
    pub to_ms: Option<i64>,
}

#[derive(Debug, Clone)]
pub struct Page<T> {
    pub items: Vec<T>,
    pub page: u64,
    pub size: u64,
    pub total_elements: u64,
}

/// An event waiting in the outbox.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OutboxEvent {
    pub id: String,
    pub event_type: String,
    /// Envelope JSON, ready to publish.
    pub body: String,
}

pub struct NewComment {
    pub post_id: String,
    pub author_id: String,
    pub body: CommentBody,
}

/// Builds the outbox event for a stored comment. Supplied by the caller so
/// the application layer does not depend on the event format.
pub trait CommentEventFactory: Send + Sync + 'static {
    fn comment_created(&self, comment: &Comment, post_author_id: &str) -> OutboxEvent;
}

/// Persistence. Rule: reads return non-deleted rows only
/// (`deleted_at IS NULL`), and comments of a deleted post are hidden.
pub trait BoardRepository: Send + Sync + 'static {
    fn insert_post(
        &self,
        author_id: &str,
        title: Title,
        content: Content,
    ) -> impl Future<Output = Result<Post, InfraError>> + Send;
    fn find_active_post(
        &self,
        id: &str,
    ) -> impl Future<Output = Result<Option<Post>, InfraError>> + Send;
    fn list_active_posts(
        &self,
        q: &PostQuery,
    ) -> impl Future<Output = Result<Page<Post>, InfraError>> + Send;
    fn soft_delete_post(&self, id: &str) -> impl Future<Output = Result<bool, InfraError>> + Send;
    /// Inserts the comment and the event built by `events` in one transaction.
    fn insert_comment_with_event<F: CommentEventFactory>(
        &self,
        comment: NewComment,
        post_author_id: &str,
        events: &F,
    ) -> impl Future<Output = Result<Comment, InfraError>> + Send;
    fn list_comments(
        &self,
        post_id: &str,
    ) -> impl Future<Output = Result<Vec<Comment>, InfraError>> + Send;
}

/// The outbox side read by the relay.
pub trait OutboxStore: Send + Sync + 'static {
    fn pending(
        &self,
        limit: u64,
    ) -> impl Future<Output = Result<Vec<OutboxEvent>, InfraError>> + Send;
    fn mark_published(&self, ids: &[String])
    -> impl Future<Output = Result<(), InfraError>> + Send;
}

/// Who may write. Asked before every post and comment, so a member who
/// withdrew cannot write with an access token that has not expired yet.
pub trait MemberDirectory: Send + Sync + 'static {
    /// `Ok(false)` for unknown or withdrawn members.
    fn is_active(&self, user_id: &str) -> impl Future<Output = Result<bool, AppError>> + Send;
}

pub struct BoardService<R, F, M> {
    repo: R,
    events: F,
    members: M,
}

impl<R: BoardRepository, F: CommentEventFactory, M: MemberDirectory> BoardService<R, F, M> {
    pub fn new(repo: R, events: F, members: M) -> Self {
        Self {
            repo,
            events,
            members,
        }
    }

    async fn ensure_member(&self, user_id: &str) -> Result<(), AppError> {
        if self.members.is_active(user_id).await? {
            Ok(())
        } else {
            Err(AppError::Forbidden)
        }
    }

    pub async fn create_post(
        &self,
        author_id: &str,
        title: &str,
        content: &str,
    ) -> Result<Post, AppError> {
        let title = Title::parse(title)?;
        let content = Content::parse(content)?;
        self.ensure_member(author_id).await?;
        Ok(self.repo.insert_post(author_id, title, content).await?)
    }

    pub async fn get_post(&self, id: &str) -> Result<Post, AppError> {
        self.repo
            .find_active_post(id)
            .await?
            .ok_or(AppError::NotFound)
    }

    pub async fn list_posts(&self, mut q: PostQuery) -> Result<Page<Post>, AppError> {
        if q.size == 0 {
            q.size = 20;
        }
        if q.size > 100 {
            return Err(AppError::InvalidQuery("size must be at most 100".into()));
        }
        if let (Some(from), Some(to)) = (q.from_ms, q.to_ms)
            && from >= to
        {
            return Err(AppError::InvalidQuery("from must be before to".into()));
        }
        Ok(self.repo.list_active_posts(&q).await?)
    }

    pub async fn delete_post(&self, id: &str, user_id: &str) -> Result<(), AppError> {
        let post = self.get_post(id).await?;
        if !post.can_be_deleted_by(user_id) {
            return Err(AppError::Forbidden);
        }
        if self.repo.soft_delete_post(id).await? {
            Ok(())
        } else {
            Err(AppError::NotFound)
        }
    }

    pub async fn add_comment(
        &self,
        post_id: &str,
        author_id: &str,
        body: &str,
    ) -> Result<Comment, AppError> {
        let body = CommentBody::parse(body)?;
        let post = self.get_post(post_id).await?;
        self.ensure_member(author_id).await?;
        let comment = NewComment {
            post_id: post.id.clone(),
            author_id: author_id.to_string(),
            body,
        };
        Ok(self
            .repo
            .insert_comment_with_event(comment, &post.author_id, &self.events)
            .await?)
    }

    pub async fn comments(&self, post_id: &str) -> Result<Vec<Comment>, AppError> {
        self.get_post(post_id).await?;
        Ok(self.repo.list_comments(post_id).await?)
    }
}
