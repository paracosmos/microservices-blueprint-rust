//! Query side: display views of posts and comments. Views are plain data
//! shaped for the API (each with its author's current nickname from the
//! author copy), read without loading the domain model, and never change
//! state.

use std::future::Future;

use blueprint_query::{Page, PageRequest, Period, Sort, SortField};

use crate::{AppError, InfraError};

/// A post as shown to readers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PostView {
    pub id: String,
    pub author_id: String,
    /// `None` when the author withdrew, was purged, or is not known to
    /// board yet (the author copy is eventually consistent).
    pub author_nickname: Option<String>,
    /// The author's photo; `None` as for the nickname, or without one.
    pub author_avatar_url: Option<String>,
    pub title: String,
    /// The post as written (Markdown).
    pub content: String,
    pub created_at_ms: i64,
    pub like_count: i64,
}

/// Most post ids one "which did I like" query may ask about.
pub const MAX_LIKED_QUERY: usize = 50;

/// A comment as shown to readers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommentView {
    pub id: String,
    pub post_id: String,
    pub author_id: String,
    /// As in [`PostView`].
    pub author_nickname: Option<String>,
    /// The author's photo; `None` as for the nickname, or without one.
    pub author_avatar_url: Option<String>,
    pub body: String,
    pub created_at_ms: i64,
}

/// What posts can be sorted by.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PostSort {
    CreatedAt,
}

impl SortField for PostSort {
    const NAMES: &'static [&'static str] = &["createdAt"];

    fn parse(name: &str) -> Option<Self> {
        (name == "createdAt").then_some(Self::CreatedAt)
    }
}

/// What a post's comments can be sorted by.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CommentSort {
    CreatedAt,
}

impl SortField for CommentSort {
    const NAMES: &'static [&'static str] = &["createdAt"];

    fn parse(name: &str) -> Option<Self> {
        (name == "createdAt").then_some(Self::CreatedAt)
    }
}

/// Read model persistence. Rows that are deleted, posts that an administrator
/// hid, and the comments of both are left out.
pub trait BoardReadModel: Send + Sync + 'static {
    fn post(&self, id: &str) -> impl Future<Output = Result<Option<PostView>, InfraError>> + Send;
    /// Whether the post exists, neither deleted nor hidden.
    fn post_visible(&self, id: &str) -> impl Future<Output = Result<bool, InfraError>> + Send;
    /// Posts created within `period`.
    fn posts(
        &self,
        page: &PageRequest,
        period: &Period,
        sort: Sort<PostSort>,
    ) -> impl Future<Output = Result<Page<PostView>, InfraError>> + Send;
    fn comment(
        &self,
        id: &str,
    ) -> impl Future<Output = Result<Option<CommentView>, InfraError>> + Send;
    /// The visible posts among `post_ids` that `user_id` liked, in any order.
    fn liked_post_ids(
        &self,
        user_id: &str,
        post_ids: &[String],
    ) -> impl Future<Output = Result<Vec<String>, InfraError>> + Send;
    fn comments(
        &self,
        post_id: &str,
        page: &PageRequest,
        sort: Sort<CommentSort>,
    ) -> impl Future<Output = Result<Page<CommentView>, InfraError>> + Send;
}

pub struct BoardQueries<Q> {
    read: Q,
}

impl<Q: BoardReadModel> BoardQueries<Q> {
    pub fn new(read: Q) -> Self {
        Self { read }
    }

    pub async fn post(&self, id: &str) -> Result<PostView, AppError> {
        self.read.post(id).await?.ok_or(AppError::NotFound)
    }

    pub async fn posts(
        &self,
        page: &PageRequest,
        period: &Period,
        sort: Sort<PostSort>,
    ) -> Result<Page<PostView>, AppError> {
        Ok(self.read.posts(page, period, sort).await?)
    }

    /// Which of `post_ids` the member liked, in the order asked, each once.
    /// Missing, hidden and deleted posts are left out.
    pub async fn liked(&self, user_id: &str, post_ids: &[String]) -> Result<Vec<String>, AppError> {
        let too_many =
            || AppError::InvalidQuery(format!("postIds may name at most {MAX_LIKED_QUERY} posts"));
        let mut asked: Vec<String> = Vec::with_capacity(MAX_LIKED_QUERY);
        for id in post_ids {
            if !id.is_empty() && !asked.contains(id) {
                if asked.len() == MAX_LIKED_QUERY {
                    return Err(too_many());
                }
                asked.push(id.clone());
            }
        }
        if asked.is_empty() {
            return Err(AppError::InvalidQuery(
                "postIds must name at least one post".into(),
            ));
        }
        let liked = self.read.liked_post_ids(user_id, &asked).await?;
        Ok(asked.into_iter().filter(|id| liked.contains(id)).collect())
    }

    /// A comment of a visible post.
    pub async fn comment(&self, id: &str) -> Result<CommentView, AppError> {
        self.read.comment(id).await?.ok_or(AppError::NotFound)
    }

    /// Comments of a visible post; any other post is not found.
    pub async fn comments(
        &self,
        post_id: &str,
        page: &PageRequest,
        sort: Sort<CommentSort>,
    ) -> Result<Page<CommentView>, AppError> {
        if !self.read.post_visible(post_id).await? {
            return Err(AppError::NotFound);
        }
        Ok(self.read.comments(post_id, page, sort).await?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// One visible post "p1"; everything else is missing.
    struct OnePost;

    fn view() -> PostView {
        PostView {
            id: "p1".into(),
            author_id: "a".into(),
            author_nickname: None,
            author_avatar_url: None,
            title: "t".into(),
            content: "c".into(),
            created_at_ms: 0,
            like_count: 0,
        }
    }

    impl BoardReadModel for OnePost {
        async fn post(&self, id: &str) -> Result<Option<PostView>, InfraError> {
            Ok((id == "p1").then(view))
        }

        async fn post_visible(&self, id: &str) -> Result<bool, InfraError> {
            Ok(id == "p1")
        }

        async fn posts(
            &self,
            page: &PageRequest,
            _: &Period,
            _: Sort<PostSort>,
        ) -> Result<Page<PostView>, InfraError> {
            Ok(Page::new(vec![view()], page, 1))
        }

        async fn comment(&self, _: &str) -> Result<Option<CommentView>, InfraError> {
            Ok(None)
        }

        async fn liked_post_ids(&self, _: &str, ids: &[String]) -> Result<Vec<String>, InfraError> {
            Ok(ids
                .iter()
                .filter(|id| id.starts_with('p'))
                .cloned()
                .collect())
        }

        async fn comments(
            &self,
            _: &str,
            page: &PageRequest,
            _: Sort<CommentSort>,
        ) -> Result<Page<CommentView>, InfraError> {
            Ok(Page::new(Vec::new(), page, 0))
        }
    }

    #[tokio::test]
    async fn missing_posts_and_comments_are_not_found() {
        let q = BoardQueries::new(OnePost);
        let (page, sort) = (PageRequest::default(), Sort::asc(CommentSort::CreatedAt));
        assert!(matches!(q.post("p2").await, Err(AppError::NotFound)));
        assert!(matches!(q.comment("c1").await, Err(AppError::NotFound)));
        assert!(matches!(
            q.comments("p2", &page, sort).await,
            Err(AppError::NotFound)
        ));
        assert!(q.comments("p1", &page, sort).await.is_ok());
    }

    #[tokio::test]
    async fn liked_keeps_the_asked_order_once_each_and_bounds_the_query() {
        let q = BoardQueries::new(OnePost);
        let ids = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let got = q.liked("u", &ids(&["p2", "x", "p1", "p2"])).await.unwrap();
        assert_eq!(got, ["p2", "p1"]);
        assert!(matches!(
            q.liked("u", &ids(&[""])).await,
            Err(AppError::InvalidQuery(_))
        ));
        let many: Vec<String> = (0..=MAX_LIKED_QUERY).map(|i| format!("p{i}")).collect();
        assert!(matches!(
            q.liked("u", &many).await,
            Err(AppError::InvalidQuery(_))
        ));
        assert_eq!(
            q.liked("u", &many[..MAX_LIKED_QUERY]).await.unwrap().len(),
            MAX_LIKED_QUERY
        );
    }
}
