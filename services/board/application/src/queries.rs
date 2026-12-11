//! Query side: display views of posts and comments. Views are plain data
//! shaped for the API (each with its author's current nickname from the
//! author copy), read without loading the domain model, and never change
//! state.

use std::future::Future;

use crate::{AppError, InfraError, MAX_PAGE, MAX_PAGE_SIZE, Page};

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

/// Read model persistence. Rule: only non-deleted rows are visible, and
/// comments of a deleted post are hidden.
pub trait BoardReadModel: Send + Sync + 'static {
    fn post(&self, id: &str) -> impl Future<Output = Result<Option<PostView>, InfraError>> + Send;
    /// Whether the post exists and is not deleted.
    fn post_visible(&self, id: &str) -> impl Future<Output = Result<bool, InfraError>> + Send;
    /// Newest first.
    fn posts(
        &self,
        q: &PostQuery,
    ) -> impl Future<Output = Result<Page<PostView>, InfraError>> + Send;
    fn comment(
        &self,
        id: &str,
    ) -> impl Future<Output = Result<Option<CommentView>, InfraError>> + Send;
    /// Oldest first.
    fn comments(
        &self,
        post_id: &str,
        page: u64,
        size: u64,
    ) -> impl Future<Output = Result<Page<CommentView>, InfraError>> + Send;
}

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

    pub async fn posts(&self, mut q: PostQuery) -> Result<Page<PostView>, AppError> {
        q.size = page_size(q.page, q.size)?;
        if let (Some(from), Some(to)) = (q.from_ms, q.to_ms)
            && from >= to
        {
            return Err(AppError::InvalidQuery("from must be before to".into()));
        }
        Ok(self.read.posts(&q).await?)
    }

    /// A visible comment (its post not deleted).
    pub async fn comment(&self, id: &str) -> Result<CommentView, AppError> {
        self.read.comment(id).await?.ok_or(AppError::NotFound)
    }

    /// Comments of a visible post; a deleted or missing post is not found.
    pub async fn comments(
        &self,
        post_id: &str,
        page: u64,
        size: u64,
    ) -> Result<Page<CommentView>, AppError> {
        let size = page_size(page, size)?;
        if !self.read.post_visible(post_id).await? {
            return Err(AppError::NotFound);
        }
        Ok(self.read.comments(post_id, page, size).await?)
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

        async fn posts(&self, q: &PostQuery) -> Result<Page<PostView>, InfraError> {
            Ok(Page {
                items: vec![view()],
                page: q.page,
                size: q.size,
                total_elements: 1,
            })
        }

        async fn comment(&self, _: &str) -> Result<Option<CommentView>, InfraError> {
            Ok(None)
        }

        async fn comments(
            &self,
            _: &str,
            page: u64,
            size: u64,
        ) -> Result<Page<CommentView>, InfraError> {
            Ok(Page {
                items: Vec::new(),
                page,
                size,
                total_elements: 0,
            })
        }
    }

    #[tokio::test]
    async fn listing_validates_size_and_range() {
        let q = BoardQueries::new(OnePost);
        let page = q.posts(PostQuery::default()).await.unwrap();
        assert_eq!(page.size, 20, "size 0 means the default");
        for bad in [
            PostQuery {
                size: MAX_PAGE_SIZE + 1,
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
            assert!(matches!(q.posts(bad).await, Err(AppError::InvalidQuery(_))));
        }
    }

    #[tokio::test]
    async fn missing_posts_and_comments_are_not_found() {
        let q = BoardQueries::new(OnePost);
        assert!(matches!(q.post("p2").await, Err(AppError::NotFound)));
        assert!(matches!(q.comment("c1").await, Err(AppError::NotFound)));
        assert!(matches!(
            q.comments("p2", 0, 0).await,
            Err(AppError::NotFound)
        ));
        assert_eq!(q.comments("p1", 0, 0).await.unwrap().size, 20);
    }
}
