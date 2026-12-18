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

/// Longest post id board stores; a longer one names no post.
pub const MAX_POST_ID: usize = 36;

/// What a like or unlike did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LikeOutcome {
    Changed,
    /// Already liked, or not liked to take back.
    Unchanged,
    /// No post everyone sees.
    NotFound,
}

/// Likes and each post's `like_count`, changed together in one transaction.
/// [`AppError::Busy`] when the post row stays locked past the wait limit.
pub trait LikeStore: Send + Sync + 'static {
    /// Adds the like and counts it, for a visible post only.
    fn like(
        &self,
        post_id: &str,
        user_id: &str,
    ) -> impl Future<Output = Result<LikeOutcome, AppError>> + Send;
    /// Removes the like and uncounts it, also on a hidden or deleted post.
    fn unlike(
        &self,
        post_id: &str,
        user_id: &str,
    ) -> impl Future<Output = Result<LikeOutcome, AppError>> + Send;
    /// Removes every like of a purged member. Returns how many it removed.
    fn forget_member(&self, user_id: &str) -> impl Future<Output = Result<u64, AppError>> + Send;
}

pub struct NewComment {
    pub post_id: String,
    pub author_id: String,
    pub body: CommentBody,
}

/// Write model persistence. Posts not visible to everyone are neither loaded
/// nor changed; every post change writes `events.post_changed` in the same
/// transaction.
pub trait PostStore: Send + Sync + 'static {
    /// The post to act on, if everyone sees it.
    fn load_post(&self, id: &str) -> impl Future<Output = Result<Option<Post>, InfraError>> + Send;
    /// Returns the new post's id.
    fn insert_post<F: BoardEventFactory>(
        &self,
        author_id: &str,
        title: Title,
        content: Content,
        events: &F,
    ) -> impl Future<Output = Result<String, InfraError>> + Send;
    /// Replaces title and content of a visible post. Returns false if none.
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
    /// transaction. Returns the stored comment, or `None` when the post was
    /// deleted or hidden meanwhile.
    fn insert_comment_with_event<F: BoardEventFactory>(
        &self,
        comment: NewComment,
        post_author_id: &str,
        events: &F,
    ) -> impl Future<Output = Result<Option<Comment>, InfraError>> + Send;
    /// The comment, if it is not deleted.
    fn load_comment(
        &self,
        id: &str,
    ) -> impl Future<Output = Result<Option<Comment>, InfraError>> + Send;
    fn soft_delete_comment(
        &self,
        id: &str,
    ) -> impl Future<Output = Result<bool, InfraError>> + Send;
}

pub struct BoardCommands<S, F, M, L> {
    store: S,
    events: F,
    members: M,
    likes: L,
}

impl<S: PostStore, F: BoardEventFactory, M: MemberAccess, L: LikeStore> BoardCommands<S, F, M, L> {
    pub fn new(store: S, events: F, members: M, likes: L) -> Self {
        Self {
            store,
            events,
            members,
            likes,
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

    /// Idempotent: liking a liked post changes nothing.
    pub async fn like_post(&self, post_id: &str, user_id: &str) -> Result<(), AppError> {
        if post_id.len() > MAX_POST_ID {
            return Err(AppError::NotFound);
        }
        self.ensure_member(user_id).await?;
        match self.likes.like(post_id, user_id).await? {
            LikeOutcome::NotFound => Err(AppError::NotFound),
            LikeOutcome::Changed | LikeOutcome::Unchanged => Ok(()),
        }
    }

    /// Idempotent: taking back a like that is not there changes nothing.
    pub async fn unlike_post(&self, post_id: &str, user_id: &str) -> Result<(), AppError> {
        if post_id.len() > MAX_POST_ID {
            return Err(AppError::NotFound);
        }
        self.ensure_member(user_id).await?;
        match self.likes.unlike(post_id, user_id).await? {
            LikeOutcome::NotFound => Err(AppError::NotFound),
            LikeOutcome::Changed | LikeOutcome::Unchanged => Ok(()),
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
            .await?
            .ok_or(AppError::NotFound)?;
        Ok(stored.id)
    }

    /// Author only; a withdrawn author is refused before anything is looked
    /// up. A comment of another post is not found.
    pub async fn delete_comment(
        &self,
        post_id: &str,
        id: &str,
        user_id: &str,
    ) -> Result<(), AppError> {
        self.ensure_member(user_id).await?;
        self.load(post_id).await?;
        let comment = self
            .store
            .load_comment(id)
            .await?
            .filter(|c| c.post_id == post_id)
            .ok_or(AppError::NotFound)?;
        if !comment.can_be_deleted_by(user_id) {
            return Err(AppError::Forbidden);
        }
        if self.store.soft_delete_comment(id).await? {
            Ok(())
        } else {
            Err(AppError::NotFound)
        }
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
        ) -> Result<Option<Comment>, InfraError> {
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
            Ok(Some(comment))
        }

        async fn load_comment(&self, id: &str) -> Result<Option<Comment>, InfraError> {
            let comments = self.comments.lock().unwrap();
            Ok(comments.iter().find(|c| c.id == id).cloned())
        }

        async fn soft_delete_comment(&self, id: &str) -> Result<bool, InfraError> {
            let mut comments = self.comments.lock().unwrap();
            let before = comments.len();
            comments.retain(|c| c.id != id);
            Ok(comments.len() < before)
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

    /// Likes of visible post "p1" only; "busy" finds the row locked.
    #[derive(Default)]
    struct FakeLikes(Mutex<Vec<(String, String)>>);

    impl LikeStore for FakeLikes {
        async fn like(&self, post: &str, user: &str) -> Result<LikeOutcome, AppError> {
            if post == "busy" {
                return Err(AppError::Busy);
            }
            if post != "p1" {
                return Ok(LikeOutcome::NotFound);
            }
            let mut rows = self.0.lock().unwrap();
            let row = (post.to_string(), user.to_string());
            if rows.contains(&row) {
                return Ok(LikeOutcome::Unchanged);
            }
            rows.push(row);
            Ok(LikeOutcome::Changed)
        }

        async fn unlike(&self, post: &str, user: &str) -> Result<LikeOutcome, AppError> {
            let mut rows = self.0.lock().unwrap();
            let before = rows.len();
            rows.retain(|(p, u)| !(p == post && u == user));
            Ok(match (rows.len() < before, post == "p1") {
                (true, _) => LikeOutcome::Changed,
                (false, true) => LikeOutcome::Unchanged,
                (false, false) => LikeOutcome::NotFound,
            })
        }

        async fn forget_member(&self, _: &str) -> Result<u64, AppError> {
            Ok(0)
        }
    }

    fn commands() -> BoardCommands<FakeStore, Events, Members, FakeLikes> {
        BoardCommands::new(FakeStore::default(), Events, Members, FakeLikes::default())
    }

    #[tokio::test]
    async fn likes_are_idempotent_and_need_an_active_member_and_a_visible_post() {
        let cmd = commands();
        cmd.like_post("p1", "u1").await.unwrap();
        cmd.like_post("p1", "u1").await.unwrap();
        assert_eq!(cmd.likes.0.lock().unwrap().len(), 1);
        cmd.unlike_post("p1", "u1").await.unwrap();
        cmd.unlike_post("p1", "u1").await.unwrap();
        assert!(cmd.likes.0.lock().unwrap().is_empty());

        let long = "p".repeat(MAX_POST_ID + 1);
        for (post, user) in [("p2", "u1"), (long.as_str(), "down")] {
            assert!(matches!(
                cmd.like_post(post, user).await,
                Err(AppError::NotFound)
            ));
            assert!(matches!(
                cmd.unlike_post(post, user).await,
                Err(AppError::NotFound)
            ));
        }
        assert!(matches!(
            cmd.like_post("p1", "withdrawn").await,
            Err(AppError::Forbidden)
        ));
        assert!(matches!(
            cmd.like_post("p1", "down").await,
            Err(AppError::Unavailable(_))
        ));
        assert!(matches!(
            cmd.like_post("busy", "u1").await,
            Err(AppError::Busy)
        ));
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
    async fn withdrawn_members_cannot_delete_posts() {
        let cmd = commands();
        let post = cmd.create_post("author", "t", "c").await.unwrap();
        let events = cmd.store.outbox.lock().unwrap().len();
        let cmd = BoardCommands::new(cmd.store, Events, Withdrawn, FakeLikes::default());
        for id in [post.as_str(), "missing"] {
            assert!(matches!(
                cmd.delete_post(id, "author").await,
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
    async fn only_the_author_deletes_a_comment_once() {
        let cmd = commands();
        let post = cmd.create_post("author", "t", "c").await.unwrap();
        let other = cmd.create_post("author", "t", "c").await.unwrap();
        let comment = cmd.add_comment(&post, "reader", "hi").await.unwrap();
        for (post, user) in [(&post, "author"), (&post, "withdrawn")] {
            let refused = cmd.delete_comment(post, &comment, user).await;
            assert!(matches!(refused, Err(AppError::Forbidden)), "{user}");
        }
        let elsewhere = cmd.delete_comment(&other, &comment, "reader").await;
        assert!(matches!(elsewhere, Err(AppError::NotFound)));
        let down = cmd.delete_comment(&post, &comment, "down").await;
        assert!(matches!(down, Err(AppError::Unavailable(_))));
        cmd.delete_comment(&post, &comment, "reader").await.unwrap();
        let again = cmd.delete_comment(&post, &comment, "reader").await;
        assert!(matches!(again, Err(AppError::NotFound)));

        let comment = cmd.add_comment(&post, "reader", "hi").await.unwrap();
        cmd.delete_post(&post, "author").await.unwrap();
        let gone = cmd.delete_comment(&post, &comment, "reader").await;
        assert!(matches!(gone, Err(AppError::NotFound)));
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
        let other = BoardCommands::new(cmd.store, Events, Withdrawn, FakeLikes::default());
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
