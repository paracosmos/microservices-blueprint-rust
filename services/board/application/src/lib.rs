//! board application layer: use cases and ports.
//!
//! Events use the Transactional Outbox pattern: a new comment and its
//! "comment created" event are written in one database transaction, and a
//! relay publishes the event afterwards. Publishing straight to the broker
//! after commit (what the original project does) loses the event if the
//! process dies in between.

use std::future::Future;

pub mod authors;
pub mod files;
pub mod search;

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
    /// An event from another service breaks its contract.
    #[error("invalid event: {0}")]
    InvalidEvent(String),
    /// A dependency (the revocation list in Redis) did not answer.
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

/// Largest page size, and the deepest page: offsets stay bounded so a
/// request cannot make the database skip millions of rows.
pub const MAX_PAGE_SIZE: u64 = 100;
pub const MAX_PAGE: u64 = 1_000;

/// The page size to use; 0 means the default of 20.
fn page_size(page: u64, size: u64) -> Result<u64, AppError> {
    if size > MAX_PAGE_SIZE {
        return Err(AppError::InvalidQuery(format!(
            "size must be at most {MAX_PAGE_SIZE}"
        )));
    }
    if page > MAX_PAGE {
        return Err(AppError::InvalidQuery(format!(
            "page must be at most {MAX_PAGE}"
        )));
    }
    Ok(if size == 0 { 20 } else { size })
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

/// Builds board's outbox events. Supplied by the caller so the application
/// layer does not depend on the event format.
pub trait BoardEventFactory: Send + Sync + 'static {
    fn comment_created(&self, comment: &Comment, post_author_id: &str) -> OutboxEvent;
    /// A post was created, edited or deleted; readers load its current state.
    fn post_changed(&self, post_id: &str) -> OutboxEvent;
}

/// Persistence. Rule: reads return non-deleted rows only
/// (`deleted_at IS NULL`), and comments of a deleted post are hidden. Every
/// post change writes `events.post_changed` in the same transaction.
pub trait BoardRepository: Send + Sync + 'static {
    fn insert_post<F: BoardEventFactory>(
        &self,
        author_id: &str,
        title: Title,
        content: Content,
        events: &F,
    ) -> impl Future<Output = Result<Post, InfraError>> + Send;
    fn find_active_post(
        &self,
        id: &str,
    ) -> impl Future<Output = Result<Option<Post>, InfraError>> + Send;
    fn list_active_posts(
        &self,
        q: &PostQuery,
    ) -> impl Future<Output = Result<Page<Post>, InfraError>> + Send;
    /// Replaces title and content of a non-deleted post. Returns false if none.
    fn update_post<F: BoardEventFactory>(
        &self,
        id: &str,
        title: &Title,
        content: &Content,
        events: &F,
    ) -> impl Future<Output = Result<bool, InfraError>> + Send;
    fn soft_delete_post<F: BoardEventFactory>(
        &self,
        id: &str,
        events: &F,
    ) -> impl Future<Output = Result<bool, InfraError>> + Send;
    /// Inserts the comment and the event built by `events` in one transaction.
    fn insert_comment_with_event<F: BoardEventFactory>(
        &self,
        comment: NewComment,
        post_author_id: &str,
        events: &F,
    ) -> impl Future<Output = Result<Comment, InfraError>> + Send;
    /// Oldest first.
    fn list_comments(
        &self,
        post_id: &str,
        page: u64,
        size: u64,
    ) -> impl Future<Output = Result<Page<Comment>, InfraError>> + Send;
}

/// Who may write. Asked before every post and comment, so a member who
/// withdrew cannot write with an access token that has not expired yet.
pub trait MemberAccess: Send + Sync + 'static {
    /// `Ok(false)` for a member whose access user revoked (withdrawn).
    fn is_active(&self, user_id: &str) -> impl Future<Output = Result<bool, AppError>> + Send;
}

pub struct BoardService<R, F, M> {
    repo: R,
    events: F,
    members: M,
}

impl<R: BoardRepository, F: BoardEventFactory, M: MemberAccess> BoardService<R, F, M> {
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
        Ok(self
            .repo
            .insert_post(author_id, title, content, &self.events)
            .await?)
    }

    pub async fn get_post(&self, id: &str) -> Result<Post, AppError> {
        self.repo
            .find_active_post(id)
            .await?
            .ok_or(AppError::NotFound)
    }

    pub async fn list_posts(&self, mut q: PostQuery) -> Result<Page<Post>, AppError> {
        q.size = page_size(q.page, q.size)?;
        if let (Some(from), Some(to)) = (q.from_ms, q.to_ms)
            && from >= to
        {
            return Err(AppError::InvalidQuery("from must be before to".into()));
        }
        Ok(self.repo.list_active_posts(&q).await?)
    }

    /// Author only (404, then 403, then 400); a withdrawn author cannot edit either.
    pub async fn update_post(
        &self,
        id: &str,
        user_id: &str,
        title: &str,
        content: &str,
    ) -> Result<Post, AppError> {
        let post = self.get_post(id).await?;
        if !post.can_be_edited_by(user_id) {
            return Err(AppError::Forbidden);
        }
        let title = Title::parse(title)?;
        let content = Content::parse(content)?;
        self.ensure_member(user_id).await?;
        if !self
            .repo
            .update_post(id, &title, &content, &self.events)
            .await?
        {
            return Err(AppError::NotFound);
        }
        Ok(Post {
            title,
            content,
            ..post
        })
    }

    pub async fn delete_post(&self, id: &str, user_id: &str) -> Result<(), AppError> {
        let post = self.get_post(id).await?;
        if !post.can_be_deleted_by(user_id) {
            return Err(AppError::Forbidden);
        }
        if self.repo.soft_delete_post(id, &self.events).await? {
            Ok(())
        } else {
            Err(AppError::NotFound)
        }
    }

    /// Moderation: removes any post and returns it. Callers must have checked the admin role.
    pub async fn delete_post_as_admin(&self, id: &str) -> Result<Post, AppError> {
        let post = self.get_post(id).await?;
        if self.repo.soft_delete_post(id, &self.events).await? {
            Ok(post)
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

    pub async fn comments(
        &self,
        post_id: &str,
        page: u64,
        size: u64,
    ) -> Result<Page<Comment>, AppError> {
        let size = page_size(page, size)?;
        self.get_post(post_id).await?;
        Ok(self.repo.list_comments(post_id, page, size).await?)
    }
}

/// Use-case rules checked against in-memory fakes of the ports. The SeaORM
/// adapters are tested separately against real databases.
#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use super::*;

    #[derive(Default)]
    struct FakeBoard {
        posts: Mutex<Vec<(Post, bool)>>,
        comments: Mutex<Vec<Comment>>,
        outbox: Mutex<Vec<OutboxEvent>>,
    }

    impl BoardRepository for FakeBoard {
        async fn insert_post<F: BoardEventFactory>(
            &self,
            author_id: &str,
            title: Title,
            content: Content,
            events: &F,
        ) -> Result<Post, InfraError> {
            let mut posts = self.posts.lock().unwrap();
            let post = Post {
                id: format!("p{}", posts.len() + 1),
                author_id: author_id.to_string(),
                title,
                content,
                created_at_ms: 0,
            };
            posts.push((post.clone(), false));
            self.outbox
                .lock()
                .unwrap()
                .push(events.post_changed(&post.id));
            Ok(post)
        }

        async fn find_active_post(&self, id: &str) -> Result<Option<Post>, InfraError> {
            Ok(self
                .posts
                .lock()
                .unwrap()
                .iter()
                .find(|(p, deleted)| !deleted && p.id == id)
                .map(|(p, _)| p.clone()))
        }

        async fn list_active_posts(&self, q: &PostQuery) -> Result<Page<Post>, InfraError> {
            let items: Vec<Post> = self
                .posts
                .lock()
                .unwrap()
                .iter()
                .filter(|(_, deleted)| !deleted)
                .map(|(p, _)| p.clone())
                .collect();
            Ok(Page {
                total_elements: items.len() as u64,
                items,
                page: q.page,
                size: q.size,
            })
        }

        async fn update_post<F: BoardEventFactory>(
            &self,
            id: &str,
            title: &Title,
            content: &Content,
            events: &F,
        ) -> Result<bool, InfraError> {
            let mut posts = self.posts.lock().unwrap();
            match posts.iter_mut().find(|(p, deleted)| !deleted && p.id == id) {
                Some(row) => {
                    row.0.title = title.clone();
                    row.0.content = content.clone();
                    self.outbox.lock().unwrap().push(events.post_changed(id));
                    Ok(true)
                }
                None => Ok(false),
            }
        }

        async fn soft_delete_post<F: BoardEventFactory>(
            &self,
            id: &str,
            events: &F,
        ) -> Result<bool, InfraError> {
            let mut posts = self.posts.lock().unwrap();
            match posts.iter_mut().find(|(p, deleted)| !deleted && p.id == id) {
                Some(row) => {
                    row.1 = true;
                    self.outbox.lock().unwrap().push(events.post_changed(id));
                    Ok(true)
                }
                None => Ok(false),
            }
        }

        async fn insert_comment_with_event<F: BoardEventFactory>(
            &self,
            c: NewComment,
            post_author_id: &str,
            events: &F,
        ) -> Result<Comment, InfraError> {
            let comment = Comment {
                id: format!("c{}", self.comments.lock().unwrap().len() + 1),
                post_id: c.post_id,
                author_id: c.author_id,
                body: c.body,
                created_at_ms: 0,
            };
            self.outbox
                .lock()
                .unwrap()
                .push(events.comment_created(&comment, post_author_id));
            self.comments.lock().unwrap().push(comment.clone());
            Ok(comment)
        }

        async fn list_comments(
            &self,
            post_id: &str,
            page: u64,
            size: u64,
        ) -> Result<Page<Comment>, InfraError> {
            let all: Vec<Comment> = self
                .comments
                .lock()
                .unwrap()
                .iter()
                .filter(|c| c.post_id == post_id)
                .cloned()
                .collect();
            Ok(Page {
                total_elements: all.len() as u64,
                items: all
                    .into_iter()
                    .skip((page * size) as usize)
                    .take(size as usize)
                    .collect(),
                page,
                size,
            })
        }
    }

    struct Events;

    impl BoardEventFactory for Events {
        fn comment_created(&self, comment: &Comment, post_author_id: &str) -> OutboxEvent {
            OutboxEvent {
                id: format!("e-{}", comment.id),
                event_type: "CommentCreated".into(),
                body: post_author_id.to_string(),
            }
        }

        fn post_changed(&self, post_id: &str) -> OutboxEvent {
            OutboxEvent {
                id: format!("e-{post_id}"),
                event_type: "PostChanged".into(),
                body: post_id.to_string(),
            }
        }
    }

    /// "withdrawn" is revoked, "down" makes the lookup fail.
    struct Members;

    impl MemberAccess for Members {
        async fn is_active(&self, user_id: &str) -> Result<bool, AppError> {
            match user_id {
                "down" => Err(AppError::Unavailable("user is down".into())),
                id => Ok(id != "withdrawn"),
            }
        }
    }

    fn board() -> BoardService<FakeBoard, Events, Members> {
        BoardService::new(FakeBoard::default(), Events, Members)
    }

    #[tokio::test]
    async fn only_active_members_write() {
        let svc = board();
        assert!(matches!(
            svc.create_post("withdrawn", "t", "c").await,
            Err(AppError::Forbidden)
        ));
        assert!(matches!(
            svc.create_post("down", "t", "c").await,
            Err(AppError::Unavailable(_))
        ));
        let post = svc.create_post("author", "t", "c").await.unwrap();
        assert!(matches!(
            svc.add_comment(&post.id, "withdrawn", "hi").await,
            Err(AppError::Forbidden)
        ));
    }

    #[tokio::test]
    async fn invalid_input_is_rejected_before_asking_the_directory() {
        let svc = board();
        assert!(matches!(
            svc.create_post("down", " ", "c").await,
            Err(AppError::Invalid(DomainError::InvalidTitle))
        ));
    }

    #[tokio::test]
    async fn listing_validates_size_and_range() {
        let svc = board();
        let page = svc.list_posts(PostQuery::default()).await.unwrap();
        assert_eq!(page.size, 20, "size 0 means the default");
        for q in [
            PostQuery {
                size: 101,
                ..Default::default()
            },
            PostQuery {
                page: MAX_PAGE + 1,
                ..Default::default()
            },
            PostQuery {
                from_ms: Some(10),
                to_ms: Some(10),
                ..Default::default()
            },
        ] {
            assert!(matches!(
                svc.list_posts(q).await,
                Err(AppError::InvalidQuery(_))
            ));
        }
    }

    #[tokio::test]
    async fn an_admin_removes_any_post_once() {
        let svc = board();
        let post = svc.create_post("author", "t", "c").await.unwrap();
        svc.delete_post_as_admin(&post.id).await.unwrap();
        assert!(matches!(
            svc.get_post(&post.id).await,
            Err(AppError::NotFound)
        ));
        assert!(matches!(
            svc.delete_post_as_admin(&post.id).await,
            Err(AppError::NotFound)
        ));
    }

    #[tokio::test]
    async fn only_the_author_deletes_and_deleted_posts_hide_their_comments() {
        let svc = board();
        let post = svc.create_post("author", "t", "c").await.unwrap();
        svc.add_comment(&post.id, "reader", "hi").await.unwrap();
        assert!(matches!(
            svc.delete_post(&post.id, "reader").await,
            Err(AppError::Forbidden)
        ));
        svc.delete_post(&post.id, "author").await.unwrap();
        assert!(matches!(
            svc.comments(&post.id, 0, 0).await,
            Err(AppError::NotFound)
        ));
        assert!(matches!(
            svc.add_comment(&post.id, "reader", "late").await,
            Err(AppError::NotFound)
        ));
    }

    #[tokio::test]
    async fn only_the_author_edits_with_valid_text() {
        let svc = board();
        let post = svc.create_post("author", "t", "c").await.unwrap();
        assert!(matches!(
            svc.update_post(&post.id, "reader", "x", "y").await,
            Err(AppError::Forbidden)
        ));
        assert!(matches!(
            svc.update_post(&post.id, "author", " ", "y").await,
            Err(AppError::Invalid(DomainError::InvalidTitle))
        ));
        let edited = svc
            .update_post(&post.id, "author", " new ", "body")
            .await
            .unwrap();
        assert_eq!(edited.title.as_str(), "new");
        assert_eq!(edited.created_at_ms, post.created_at_ms);
        assert_eq!(
            svc.get_post(&post.id).await.unwrap().content.as_str(),
            "body"
        );

        svc.delete_post(&post.id, "author").await.unwrap();
        assert!(matches!(
            svc.update_post(&post.id, "author", "x", "y").await,
            Err(AppError::NotFound)
        ));
    }

    #[tokio::test]
    async fn a_withdrawn_author_cannot_edit() {
        let svc = board();
        let post = svc.create_post("author", "t", "c").await.unwrap();
        // Same author id, now reported withdrawn by the directory.
        let other = BoardService::new(svc.repo, Events, Withdrawn);
        assert!(matches!(
            other.update_post(&post.id, "author", "x", "y").await,
            Err(AppError::Forbidden)
        ));
    }

    struct Withdrawn;

    impl MemberAccess for Withdrawn {
        async fn is_active(&self, _: &str) -> Result<bool, AppError> {
            Ok(false)
        }
    }

    #[tokio::test]
    async fn a_comment_queues_one_event_addressed_to_the_post_author() {
        let svc = board();
        let post = svc.create_post("author", "t", "c").await.unwrap();
        let comment = svc.add_comment(&post.id, "reader", "hi").await.unwrap();
        let outbox = svc.repo.outbox.lock().unwrap().clone();
        let comments: Vec<_> = outbox
            .iter()
            .filter(|e| e.event_type == "CommentCreated")
            .collect();
        assert_eq!(comments.len(), 1);
        assert_eq!(comments[0].id, format!("e-{}", comment.id));
        assert_eq!(comments[0].body, "author");
    }

    #[tokio::test]
    async fn every_post_change_queues_a_post_event() {
        // given
        let svc = board();
        let post = svc.create_post("author", "t", "c").await.unwrap();
        // when
        svc.update_post(&post.id, "author", "t2", "c2")
            .await
            .unwrap();
        svc.delete_post(&post.id, "author").await.unwrap();
        // then
        let outbox = svc.repo.outbox.lock().unwrap().clone();
        let changes: Vec<_> = outbox
            .iter()
            .filter(|e| e.event_type == "PostChanged")
            .map(|e| e.body.as_str())
            .collect();
        assert_eq!(changes, [post.id.as_str(); 3]);
    }
}
