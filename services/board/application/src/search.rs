//! Post search: a read model in a search engine (CQRS). board's database
//! stays the source of truth; an indexer turns board's own events into
//! documents by reading the current state again, so a replayed or late event
//! never writes stale data for long. Search results are eventually consistent.

use std::future::Future;

use crate::{AppError, InfraError, MAX_PAGE_SIZE, Page};

/// Longest search text, in characters.
pub const MAX_QUERY_CHARS: usize = 100;
/// Deepest result the engine returns (`index.max_result_window`).
pub const MAX_RESULT_WINDOW: u64 = 10_000;
/// Posts read from the database per batch when an author changes or the
/// index is rebuilt.
pub const BATCH: u64 = 500;

/// One searchable post, with the author's nickname at indexing time.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PostDocument {
    pub id: String,
    pub author_id: String,
    /// `None` when the author withdrew, was purged, or is not known yet.
    pub author_nickname: Option<String>,
    pub title: String,
    /// The post as written (Markdown).
    pub content: String,
    pub created_at_ms: i64,
}

/// The current state of posts, read from board's database.
pub trait PostSource: Send + Sync + 'static {
    /// The post if it exists and is not deleted.
    fn post(
        &self,
        id: &str,
    ) -> impl Future<Output = Result<Option<PostDocument>, InfraError>> + Send;
    /// Non-deleted posts with an id after `after`, in id order; all authors
    /// when `author_id` is `None`.
    fn posts_after(
        &self,
        author_id: Option<&str>,
        after: Option<&str>,
        limit: u64,
    ) -> impl Future<Output = Result<Vec<PostDocument>, InfraError>> + Send;
}

/// The search engine. Writes go to the index searches read from, except
/// during a rebuild, when they go to the new index.
pub trait SearchIndex: Send + Sync + 'static {
    /// Adds or replaces documents.
    fn upsert(&self, docs: &[PostDocument]) -> impl Future<Output = Result<(), InfraError>> + Send;
    /// Removes documents; a missing one is not an error.
    fn remove(&self, ids: &[String]) -> impl Future<Output = Result<(), InfraError>> + Send;
    /// Matches `text` against title and content, best match first.
    fn search(
        &self,
        text: &str,
        from: u64,
        size: u64,
    ) -> impl Future<Output = Result<(Vec<PostDocument>, u64), InfraError>> + Send;
    /// Creates a new index and sends writes there. Returns its name.
    fn begin_rebuild(&self) -> impl Future<Output = Result<String, InfraError>> + Send;
    /// Adds documents to the new index unless a write already put them there.
    fn backfill(
        &self,
        docs: &[PostDocument],
    ) -> impl Future<Output = Result<(), InfraError>> + Send;
    /// Sends searches to `index` and deletes the older indexes.
    fn finish_rebuild(&self, index: &str) -> impl Future<Output = Result<(), InfraError>> + Send;
}

pub struct SearchService<S, I> {
    source: S,
    index: I,
}

/// A search engine that did not answer makes search unavailable (503), not
/// broken.
fn unavailable(e: InfraError) -> AppError {
    AppError::Unavailable(format!("search engine: {}", e.0))
}

impl<S: PostSource, I: SearchIndex> SearchService<S, I> {
    pub fn new(source: S, index: I) -> Self {
        Self { source, index }
    }

    /// Brings one post's document up to date: written if the post exists,
    /// removed if it was deleted.
    pub async fn index_post(&self, post_id: &str) -> Result<(), AppError> {
        match self.source.post(post_id).await? {
            Some(doc) => self.index.upsert(&[doc]).await,
            None => self.index.remove(&[post_id.to_string()]).await,
        }
        .map_err(unavailable)
    }

    /// Rewrites every post of an author whose nickname or status changed.
    pub async fn index_author(&self, author_id: &str) -> Result<u64, AppError> {
        let mut after: Option<String> = None;
        let mut written = 0;
        loop {
            let docs = self
                .source
                .posts_after(Some(author_id), after.as_deref(), BATCH)
                .await?;
            let Some(last) = docs.last() else {
                return Ok(written);
            };
            after = Some(last.id.clone());
            self.index.upsert(&docs).await.map_err(unavailable)?;
            written += docs.len() as u64;
        }
    }

    /// Searches title and content. `size` 0 means 20.
    pub async fn search(
        &self,
        text: &str,
        page: u64,
        size: u64,
    ) -> Result<Page<PostDocument>, AppError> {
        let text = text.trim();
        let chars = text.chars().count();
        if !(1..=MAX_QUERY_CHARS).contains(&chars) {
            return Err(AppError::InvalidQuery(format!(
                "q must be 1 to {MAX_QUERY_CHARS} characters"
            )));
        }
        if size > MAX_PAGE_SIZE {
            return Err(AppError::InvalidQuery(format!(
                "size must be at most {MAX_PAGE_SIZE}"
            )));
        }
        let size = if size == 0 { 20 } else { size };
        let end = page.saturating_add(1).saturating_mul(size);
        if end > MAX_RESULT_WINDOW {
            return Err(AppError::InvalidQuery(format!(
                "only the first {MAX_RESULT_WINDOW} results can be paged"
            )));
        }
        let (items, total) = self
            .index
            .search(text, page * size, size)
            .await
            .map_err(unavailable)?;
        Ok(Page {
            items,
            page,
            size,
            total_elements: total,
        })
    }

    /// Builds a new index from the database and switches searches to it.
    /// Writes made meanwhile go to the new index and are kept.
    pub async fn rebuild(&self) -> Result<u64, AppError> {
        let index = self.index.begin_rebuild().await.map_err(unavailable)?;
        let mut after: Option<String> = None;
        let mut written = 0;
        loop {
            let docs = self
                .source
                .posts_after(None, after.as_deref(), BATCH)
                .await?;
            let Some(last) = docs.last() else {
                break;
            };
            after = Some(last.id.clone());
            self.index.backfill(&docs).await.map_err(unavailable)?;
            written += docs.len() as u64;
        }
        self.index
            .finish_rebuild(&index)
            .await
            .map_err(unavailable)?;
        Ok(written)
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::sync::Mutex;

    use super::*;

    fn doc(id: &str, author: &str) -> PostDocument {
        PostDocument {
            id: id.into(),
            author_id: author.into(),
            author_nickname: Some(format!("{author}-name")),
            title: format!("title {id}"),
            content: "content".into(),
            created_at_ms: 0,
        }
    }

    #[derive(Default)]
    struct Posts(Mutex<BTreeMap<String, PostDocument>>);

    impl PostSource for Posts {
        async fn post(&self, id: &str) -> Result<Option<PostDocument>, InfraError> {
            Ok(self.0.lock().unwrap().get(id).cloned())
        }
        async fn posts_after(
            &self,
            author_id: Option<&str>,
            after: Option<&str>,
            limit: u64,
        ) -> Result<Vec<PostDocument>, InfraError> {
            Ok(self
                .0
                .lock()
                .unwrap()
                .values()
                .filter(|d| author_id.is_none_or(|a| d.author_id == a))
                .filter(|d| after.is_none_or(|a| d.id.as_str() > a))
                .take(limit as usize)
                .cloned()
                .collect())
        }
    }

    /// `down` makes every call fail.
    #[derive(Default)]
    struct Engine {
        docs: Mutex<BTreeMap<String, PostDocument>>,
        backfilled: Mutex<u64>,
        down: bool,
    }

    impl Engine {
        fn check(&self) -> Result<(), InfraError> {
            if self.down {
                Err(InfraError("connection refused".into()))
            } else {
                Ok(())
            }
        }
    }

    impl SearchIndex for Engine {
        async fn upsert(&self, docs: &[PostDocument]) -> Result<(), InfraError> {
            self.check()?;
            let mut all = self.docs.lock().unwrap();
            for d in docs {
                all.insert(d.id.clone(), d.clone());
            }
            Ok(())
        }
        async fn remove(&self, ids: &[String]) -> Result<(), InfraError> {
            self.check()?;
            let mut all = self.docs.lock().unwrap();
            for id in ids {
                all.remove(id);
            }
            Ok(())
        }
        async fn search(
            &self,
            text: &str,
            from: u64,
            size: u64,
        ) -> Result<(Vec<PostDocument>, u64), InfraError> {
            self.check()?;
            let hits: Vec<_> = self
                .docs
                .lock()
                .unwrap()
                .values()
                .filter(|d| d.title.contains(text))
                .cloned()
                .collect();
            let total = hits.len() as u64;
            Ok((
                hits.into_iter()
                    .skip(from as usize)
                    .take(size as usize)
                    .collect(),
                total,
            ))
        }
        async fn begin_rebuild(&self) -> Result<String, InfraError> {
            self.check()?;
            Ok("posts-2".into())
        }
        async fn backfill(&self, docs: &[PostDocument]) -> Result<(), InfraError> {
            *self.backfilled.lock().unwrap() += docs.len() as u64;
            self.upsert(docs).await
        }
        async fn finish_rebuild(&self, _: &str) -> Result<(), InfraError> {
            self.check()
        }
    }

    fn service(posts: &[PostDocument]) -> SearchService<Posts, Engine> {
        let source = Posts::default();
        for p in posts {
            source.0.lock().unwrap().insert(p.id.clone(), p.clone());
        }
        SearchService::new(source, Engine::default())
    }

    #[tokio::test]
    async fn a_post_is_indexed_from_its_current_state_and_removed_once_deleted() {
        // given
        let svc = service(&[doc("p1", "a")]);
        // when
        svc.index_post("p1").await.unwrap();
        // then
        assert!(svc.index.docs.lock().unwrap().contains_key("p1"));
        // when
        svc.source.0.lock().unwrap().remove("p1");
        svc.index_post("p1").await.unwrap();
        // then
        assert!(svc.index.docs.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn an_author_change_rewrites_only_that_authors_posts() {
        // given
        let mut posts: Vec<_> = (0..BATCH + 3)
            .map(|i| doc(&format!("p{i:04}"), "a"))
            .collect();
        posts.push(doc("q1", "b"));
        let svc = service(&posts);
        // when
        let written = svc.index_author("a").await.unwrap();
        // then
        assert_eq!(written, BATCH + 3);
        assert!(!svc.index.docs.lock().unwrap().contains_key("q1"));
    }

    #[tokio::test]
    async fn search_validates_the_query_and_pages() {
        let svc = service(&[doc("p1", "a"), doc("p2", "a")]);
        svc.rebuild().await.unwrap();
        let page = svc.search(" title ", 0, 1).await.unwrap();
        assert_eq!((page.items.len(), page.total_elements), (1, 2));
        assert_eq!(svc.search("title", 0, 0).await.unwrap().size, 20);
        for (text, page, size) in [
            ("  ", 0, 10),
            (&"x".repeat(MAX_QUERY_CHARS + 1)[..], 0, 10),
            ("title", 0, MAX_PAGE_SIZE + 1),
            ("title", MAX_RESULT_WINDOW / 100, 100),
        ] {
            assert!(
                matches!(
                    svc.search(text, page, size).await,
                    Err(AppError::InvalidQuery(_))
                ),
                "{text:?} {page} {size}"
            );
        }
    }

    #[tokio::test]
    async fn an_engine_that_does_not_answer_makes_search_unavailable() {
        let svc = SearchService::new(
            Posts::default(),
            Engine {
                down: true,
                ..Engine::default()
            },
        );
        assert!(matches!(
            svc.search("x", 0, 10).await,
            Err(AppError::Unavailable(_))
        ));
        assert!(matches!(
            svc.index_post("p1").await,
            Err(AppError::Unavailable(_))
        ));
    }

    #[tokio::test]
    async fn rebuild_backfills_every_post() {
        let posts: Vec<_> = (0..BATCH * 2 + 1)
            .map(|i| doc(&format!("p{i:04}"), "a"))
            .collect();
        let svc = service(&posts);
        assert_eq!(svc.rebuild().await.unwrap(), BATCH * 2 + 1);
        assert_eq!(*svc.index.backfilled.lock().unwrap(), BATCH * 2 + 1);
    }
}
