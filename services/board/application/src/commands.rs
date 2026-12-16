//! Command side: changes to posts and comments. Each command loads the
//! post it acts on, checks the domain rules, and saves the change with its
//! outbox event in one transaction. Commands return only what the caller
//! cannot know yet (a new id); the result is read back through
//! [`crate::queries`].

use std::future::Future;

use board_domain::{Comment, CommentBody, Content, Post, Title};

use crate::{AppError, InfraError, OutboxEvent};

/// Builds board's outbox events. Supplied by the caller so the application
/// layer does not depend on the event format.
pub trait BoardEventFactory: Send + Sync + 'static {
    fn comment_created(&self, comment: &Comment, post_author_id: &str) -> OutboxEvent;
    /// A post was created, edited or deleted; readers load its current state.
    fn post_changed(&self, post_id: &str) -> OutboxEvent;
}

/// Who may write. Asked before every change to a post or comment and before every
/// file request, so a member who withdrew cannot write with an access token that has not expired yet.
pub trait MemberAccess: Send + Sync + 'static {
    /// `Ok(false)` for a member whose access user revoked (withdrawn).
    fn is_active(&self, user_id: &str) -> impl Future<Output = Result<bool, AppError>> + Send;
}

pub struct NewComment {
    pub post_id: String,
    pub author_id: String,
    pub body: CommentBody,
}

/// Write model persistence. Only non-deleted posts are loaded or changed,
/// and every post change writes `events.post_changed` in the same
/// transaction.
pub trait PostStore: Send + Sync + 'static {
    /// The post to act on, if it exists and is not deleted.
    fn load_post(&self, id: &str) -> impl Future<Output = Result<Option<Post>, InfraError>> + Send;
    /// Returns the new post's id.
    fn insert_post<F: BoardEventFactory>(
        &self,
        author_id: &str,
        title: Title,
        content: Content,
        events: &F,
    ) -> impl Future<Output = Result<String, InfraError>> + Send;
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
    /// Inserts the comment and the event built by `events` in one
    /// transaction. Returns the stored comment.
    fn insert_comment_with_event<F: BoardEventFactory>(
        &self,
        comment: NewComment,
        post_author_id: &str,
        events: &F,
    ) -> impl Future<Output = Result<Comment, InfraError>> + Send;
}

pub struct BoardCommands<S, F, M> {
    store: S,
    events: F,
    members: M,
}

impl<S: PostStore, F: BoardEventFactory, M: MemberAccess> BoardCommands<S, F, M> {
    pub fn new(store: S, events: F, members: M) -> Self {
        Self {
            store,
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

    async fn load(&self, id: &str) -> Result<Post, AppError> {
        self.store.load_post(id).await?.ok_or(AppError::NotFound)
    }

    /// Returns the new post's id.
    pub async fn create_post(
        &self,
        author_id: &str,
        title: &str,
        content: &str,
    ) -> Result<String, AppError> {
        let title = Title::parse(title)?;
        let content = Content::parse(content)?;
        self.ensure_member(author_id).await?;
        Ok(self
            .store
            .insert_post(author_id, title, content, &self.events)
            .await?)
    }

    /// Author only (404, then 403, then 400); a withdrawn author cannot edit either.
    pub async fn update_post(
        &self,
        id: &str,
        user_id: &str,
        title: &str,
        content: &str,
    ) -> Result<(), AppError> {
        let post = self.load(id).await?;
        if !post.can_be_edited_by(user_id) {
            return Err(AppError::Forbidden);
        }
        let title = Title::parse(title)?;
        let content = Content::parse(content)?;
        self.ensure_member(user_id).await?;
        if self
            .store
            .update_post(id, &title, &content, &self.events)
            .await?
        {
            Ok(())
        } else {
            Err(AppError::NotFound)
        }
    }

    /// Author only; a withdrawn author is refused before the post is looked up.
    pub async fn delete_post(&self, id: &str, user_id: &str) -> Result<(), AppError> {
        self.ensure_member(user_id).await?;
        let post = self.load(id).await?;
        if !post.can_be_deleted_by(user_id) {
            return Err(AppError::Forbidden);
        }
        if self.store.soft_delete_post(id, &self.events).await? {
            Ok(())
        } else {
            Err(AppError::NotFound)
        }
    }

    /// Moderation: removes any post. Callers must have checked the admin
    /// role; a withdrawn admin is refused here. Returns the removed post's
    /// author id, for the audit log.
    pub async fn delete_post_as_admin(&self, id: &str, admin_id: &str) -> Result<String, AppError> {
        self.ensure_member(admin_id).await?;
        let post = self.load(id).await?;
        if self.store.soft_delete_post(id, &self.events).await? {
            Ok(post.author_id)
        } else {
            Err(AppError::NotFound)
        }
    }

    /// Returns the new comment's id.
    pub async fn add_comment(
        &self,
        post_id: &str,
        author_id: &str,
        body: &str,
    ) -> Result<String, AppError> {
        let body = CommentBody::parse(body)?;
        let post = self.load(post_id).await?;
        self.ensure_member(author_id).await?;
        let comment = NewComment {
            post_id: post.id,
            author_id: author_id.to_string(),
            body,
        };
        let stored = self
            .store
            .insert_comment_with_event(comment, &post.author_id, &self.events)
            .await?;
        Ok(stored.id)
    }
}

/// Command rules checked against an in-memory fake of the write port. The
/// SeaORM adapter is tested separately against real databases.
#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use board_domain::DomainError;

    use super::*;

    #[derive(Default)]
    struct FakeStore {
        posts: Mutex<Vec<(Post, bool)>>,
        comments: Mutex<Vec<Comment>>,
        outbox: Mutex<Vec<OutboxEvent>>,
    }

    impl FakeStore {
        fn active(&self, id: &str) -> Option<Post> {
            self.posts
                .lock()
                .unwrap()
                .iter()
                .find(|(p, deleted)| !deleted && p.id == id)
                .map(|(p, _)| p.clone())
        }
    }

    impl PostStore for FakeStore {
        async fn load_post(&self, id: &str) -> Result<Option<Post>, InfraError> {
            Ok(self.active(id))
        }

        async fn insert_post<F: BoardEventFactory>(
            &self,
            author_id: &str,
            title: Title,
            content: Content,
            events: &F,
        ) -> Result<String, InfraError> {
            let mut posts = self.posts.lock().unwrap();
            let id = format!("p{}", posts.len() + 1);
            posts.push((
                Post {
                    id: id.clone(),
                    author_id: author_id.to_string(),
                    title,
                    content,
                    created_at_ms: 0,
                },
                false,
            ));
            self.outbox.lock().unwrap().push(events.post_changed(&id));
            Ok(id)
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

    fn commands() -> BoardCommands<FakeStore, Events, Members> {
        BoardCommands::new(FakeStore::default(), Events, Members)
    }

    #[tokio::test]
    async fn only_active_members_write() {
        let cmd = commands();
        assert!(matches!(
            cmd.create_post("withdrawn", "t", "c").await,
            Err(AppError::Forbidden)
        ));
        assert!(matches!(
            cmd.create_post("down", "t", "c").await,
            Err(AppError::Unavailable(_))
        ));
        let post = cmd.create_post("author", "t", "c").await.unwrap();
        assert!(matches!(
            cmd.add_comment(&post, "withdrawn", "hi").await,
            Err(AppError::Forbidden)
        ));
    }

    #[tokio::test]
    async fn invalid_input_is_rejected_before_asking_the_directory() {
        let cmd = commands();
        assert!(matches!(
            cmd.create_post("down", " ", "c").await,
            Err(AppError::Invalid(DomainError::InvalidTitle))
        ));
    }

    #[tokio::test]
    async fn an_admin_removes_any_post_once() {
        let cmd = commands();
        let post = cmd.create_post("author", "t", "c").await.unwrap();
        assert_eq!(
            cmd.delete_post_as_admin(&post, "admin").await.unwrap(),
            "author"
        );
        assert!(cmd.store.active(&post).is_none());
        assert!(matches!(
            cmd.delete_post_as_admin(&post, "admin").await,
            Err(AppError::NotFound)
        ));
    }

    #[tokio::test]
    async fn withdrawn_members_cannot_delete_posts() {
        let cmd = commands();
        let post = cmd.create_post("author", "t", "c").await.unwrap();
        let events = cmd.store.outbox.lock().unwrap().len();
        // The author and an admin, each now reported withdrawn.
        let cmd = BoardCommands::new(cmd.store, Events, Withdrawn);
        for id in [post.as_str(), "missing"] {
            assert!(matches!(
                cmd.delete_post(id, "author").await,
                Err(AppError::Forbidden)
            ));
            assert!(matches!(
                cmd.delete_post_as_admin(id, "admin").await,
                Err(AppError::Forbidden)
            ));
        }
        assert!(cmd.store.active(&post).is_some());
        assert_eq!(cmd.store.outbox.lock().unwrap().len(), events);
    }

    #[tokio::test]
    async fn posts_are_not_deleted_while_the_member_check_is_down() {
        let cmd = commands();
        let post = cmd.create_post("author", "t", "c").await.unwrap();
        for id in [post.as_str(), "missing"] {
            assert!(matches!(
                cmd.delete_post(id, "down").await,
                Err(AppError::Unavailable(_))
            ));
            assert!(matches!(
                cmd.delete_post_as_admin(id, "down").await,
                Err(AppError::Unavailable(_))
            ));
        }
        assert!(cmd.store.active(&post).is_some());
    }

    #[tokio::test]
    async fn only_the_author_deletes_and_a_deleted_post_takes_no_comments() {
        let cmd = commands();
        let post = cmd.create_post("author", "t", "c").await.unwrap();
        cmd.add_comment(&post, "reader", "hi").await.unwrap();
        assert!(matches!(
            cmd.delete_post(&post, "reader").await,
            Err(AppError::Forbidden)
        ));
        cmd.delete_post(&post, "author").await.unwrap();
        assert!(matches!(
            cmd.add_comment(&post, "reader", "late").await,
            Err(AppError::NotFound)
        ));
    }

    #[tokio::test]
    async fn only_the_author_edits_with_valid_text() {
        let cmd = commands();
        let post = cmd.create_post("author", "t", "c").await.unwrap();
        assert!(matches!(
            cmd.update_post(&post, "reader", "x", "y").await,
            Err(AppError::Forbidden)
        ));
        assert!(matches!(
            cmd.update_post(&post, "author", " ", "y").await,
            Err(AppError::Invalid(DomainError::InvalidTitle))
        ));
        cmd.update_post(&post, "author", " new ", "body")
            .await
            .unwrap();
        let stored = cmd.store.active(&post).unwrap();
        assert_eq!(stored.title.as_str(), "new");
        assert_eq!(stored.content.as_str(), "body");

        cmd.delete_post(&post, "author").await.unwrap();
        assert!(matches!(
            cmd.update_post(&post, "author", "x", "y").await,
            Err(AppError::NotFound)
        ));
    }

    #[tokio::test]
    async fn a_withdrawn_author_cannot_edit() {
        let cmd = commands();
        let post = cmd.create_post("author", "t", "c").await.unwrap();
        // Same author id, now reported withdrawn by the directory.
        let other = BoardCommands::new(cmd.store, Events, Withdrawn);
        assert!(matches!(
            other.update_post(&post, "author", "x", "y").await,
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
        let cmd = commands();
        let post = cmd.create_post("author", "t", "c").await.unwrap();
        let comment = cmd.add_comment(&post, "reader", "hi").await.unwrap();
        let outbox = cmd.store.outbox.lock().unwrap().clone();
        let comments: Vec<_> = outbox
            .iter()
            .filter(|e| e.event_type == "CommentCreated")
            .collect();
        assert_eq!(comments.len(), 1);
        assert_eq!(comments[0].id, format!("e-{comment}"));
        assert_eq!(comments[0].body, "author");
    }

    #[tokio::test]
    async fn every_post_change_queues_a_post_event() {
        // given
        let cmd = commands();
        let post = cmd.create_post("author", "t", "c").await.unwrap();
        // when
        cmd.update_post(&post, "author", "t2", "c2").await.unwrap();
        cmd.delete_post(&post, "author").await.unwrap();
        // then
        let outbox = cmd.store.outbox.lock().unwrap().clone();
        let changes: Vec<_> = outbox
            .iter()
            .filter(|e| e.event_type == "PostChanged")
            .map(|e| e.body.as_str())
            .collect();
        assert_eq!(changes, [post.as_str(); 3]);
    }
}
