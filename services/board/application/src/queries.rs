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
    pub title: String,
    /// The post as written (Markdown).
    pub content: String,
    pub created_at_ms: i64,
}

/// A comment as shown to readers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommentView {
    pub id: String,
    pub post_id: String,
    pub author_id: String,
    /// As in [`PostView`].
    pub author_nickname: Option<String>,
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

/// Read model persistence. Rule: only non-deleted rows are visible, and
/// comments of a deleted post are hidden.
pub trait BoardReadModel: Send + Sync + 'static {
    fn post(&self, id: &str) -> impl Future<Output = Result<Option<PostView>, InfraError>> + Send;
    /// Whether the post exists and is not deleted.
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

    /// A visible comment (its post not deleted).
    pub async fn comment(&self, id: &str) -> Result<CommentView, AppError> {
        self.read.comment(id).await?.ok_or(AppError::NotFound)
    }

    /// Comments of a visible post; a deleted or missing post is not found.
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
            title: "t".into(),
            content: "c".into(),
            created_at_ms: 0,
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
}
