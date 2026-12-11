//! Post search: a search index in a separate store, kept as a projection of
//! board's database (the source of truth). The index only decides which
//! posts match and in what order; the posts shown are read from the
//! database, so a deleted post or an old nickname never comes back from a
//! stale document. Which posts match is eventually consistent.
//!
//! [`SearchService`] has two roles: the projector ([`SearchService::index_post`]
//! on board's post events, which carry ids only, and
//! [`SearchService::rebuild`]) writes the index from the current state;
//! the query ([`SearchService::search`]) reads it and changes nothing.

use std::collections::{HashMap, HashSet};
use std::future::Future;

use crate::{AppError, InfraError, MAX_PAGE_SIZE, Page};

/// Longest search text, in characters.
pub const MAX_QUERY_CHARS: usize = 100;
/// Deepest result that can be paged to; deeper pages cost the engine more.
pub const MAX_RESULT_WINDOW: u64 = 1_000;
/// Posts read from the database per batch when the index is rebuilt.
pub const BATCH: u64 = 500;

/// One post with its author's current nickname, read from the database.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PostDocument {
    pub id: String,
    pub author_id: String,
    /// `None` when the author withdrew, was purged, or is not known yet.
    /// Not indexed: read again for every result.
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
    /// Non-deleted posts with an id after `after`, in id order.
    fn posts_after(
        &self,
        after: Option<&str>,
        limit: u64,
    ) -> impl Future<Output = Result<Vec<PostDocument>, InfraError>> + Send;
    /// The non-deleted posts among `ids`, in any order.
    fn posts(
        &self,
        ids: &[String],
    ) -> impl Future<Output = Result<Vec<PostDocument>, InfraError>> + Send;
}

/// The search engine. Writes go to the index searches read from, except
/// during a rebuild, when they go to the new index.
pub trait SearchIndex: Send + Sync + 'static {
    /// Adds or replaces documents.
    fn upsert(&self, docs: &[PostDocument]) -> impl Future<Output = Result<(), InfraError>> + Send;
    /// Removes documents; a missing one is not an error.
    fn remove(&self, ids: &[String]) -> impl Future<Output = Result<(), InfraError>> + Send;
    /// Ids of the posts matching `text` in title and content, best match
    /// first, and how many match.
    fn search(
        &self,
        text: &str,
        from: u64,
        size: u64,
    ) -> impl Future<Output = Result<(Vec<String>, u64), InfraError>> + Send;
    /// Creates a new index and sends writes there. Returns its name.
    fn begin_rebuild(&self) -> impl Future<Output = Result<String, InfraError>> + Send;
    /// Adds documents to the new index unless a write already put them there.
    fn backfill(
        &self,
        docs: &[PostDocument],
    ) -> impl Future<Output = Result<(), InfraError>> + Send;
    /// Sends searches to `index` and deletes the older indexes.
    fn finish_rebuild(&self, index: &str) -> impl Future<Output = Result<(), InfraError>> + Send;
    /// Gives up a rebuild: writes go back to the index searches read, and
    /// `index` is deleted.
    fn abort_rebuild(&self, index: &str) -> impl Future<Output = Result<(), InfraError>> + Send;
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
        let (ids, total) = self
            .index
            .search(text, page * size, size)
            .await
            .map_err(unavailable)?;
        let found: HashMap<String, PostDocument> = self
            .source
            .posts(&ids)
            .await?
            .into_iter()
            .map(|d| (d.id.clone(), d))
            .collect();
        let mut items = Vec::with_capacity(ids.len());
        let mut gone = Vec::new();
        let mut seen = HashSet::new();
        for id in ids {
            match found.get(&id) {
                Some(doc) if seen.insert(id.clone()) => items.push(doc.clone()),
                Some(_) => {}
                None => gone.push(id),
            }
        }
        if !gone.is_empty() {
            // A document the indexer has not removed yet: removed now, best effort.
            if let Err(e) = self.index.remove(&gone).await {
                tracing::warn!(error = %e.0, "removing stale search documents");
            }
        }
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
        let finished = match self.backfill().await {
            Ok(written) => self
                .index
                .finish_rebuild(&index)
                .await
                .map(|()| written)
                .map_err(unavailable),
            Err(e) => Err(e),
        };
        if finished.is_err()
            && let Err(e) = self.index.abort_rebuild(&index).await
        {
            tracing::error!(
                %index,
                error = %e.0,
                "rebuild failed and writes still go to the new index: run reindex-search again"
            );
        }
        finished
    }

    /// Copies every post into the index being rebuilt. A post deleted while
    /// its batch was copied is removed again afterwards.
    async fn backfill(&self) -> Result<u64, AppError> {
        let mut after: Option<String> = None;
        let mut written = 0;
        loop {
            let docs = self.source.posts_after(after.as_deref(), BATCH).await?;
            let Some(last) = docs.last() else {
                return Ok(written);
            };
            after = Some(last.id.clone());
            self.index.backfill(&docs).await.map_err(unavailable)?;
            let ids: Vec<String> = docs.iter().map(|d| d.id.clone()).collect();
            let alive: HashSet<String> = self
                .source
                .posts(&ids)
                .await?
                .into_iter()
                .map(|d| d.id)
                .collect();
            let gone: Vec<String> = ids.into_iter().filter(|id| !alive.contains(id)).collect();
            self.index.remove(&gone).await.map_err(unavailable)?;
            written += docs.len() as u64;
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::sync::{Arc, Mutex};

    use super::*;

    fn doc(id: &str) -> PostDocument {
        PostDocument {
            id: id.into(),
            author_id: "a".into(),
            author_nickname: Some("kim".into()),
            title: format!("title {id}"),
            content: "content".into(),
            created_at_ms: 0,
        }
    }

    type Rows = Arc<Mutex<BTreeMap<String, PostDocument>>>;

    #[derive(Default)]
    struct Posts(Rows);

    impl PostSource for Posts {
        async fn post(&self, id: &str) -> Result<Option<PostDocument>, InfraError> {
            Ok(self.0.lock().unwrap().get(id).cloned())
        }
        async fn posts_after(
            &self,
            after: Option<&str>,
            limit: u64,
        ) -> Result<Vec<PostDocument>, InfraError> {
            Ok(self
                .0
                .lock()
                .unwrap()
                .values()
                .filter(|d| after.is_none_or(|a| d.id.as_str() > a))
                .take(limit as usize)
                .cloned()
                .collect())
        }
        async fn posts(&self, ids: &[String]) -> Result<Vec<PostDocument>, InfraError> {
            let rows = self.0.lock().unwrap();
            Ok(ids.iter().filter_map(|id| rows.get(id).cloned()).collect())
        }
    }

    /// `down` makes every call fail; `delete_on_backfill` deletes that post
    /// from the database while its batch is copied.
    #[derive(Default)]
    struct Engine {
        docs: Mutex<BTreeMap<String, PostDocument>>,
        down: bool,
        rows: Rows,
        delete_on_backfill: Option<String>,
        aborted: Mutex<bool>,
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
        ) -> Result<(Vec<String>, u64), InfraError> {
            self.check()?;
            let hits: Vec<_> = self
                .docs
                .lock()
                .unwrap()
                .values()
                .filter(|d| d.title.contains(text))
                .map(|d| d.id.clone())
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
            self.upsert(docs).await?;
            if let Some(id) = &self.delete_on_backfill {
                self.rows.lock().unwrap().remove(id);
                // The indexer's delete arrives before the copy: nothing to remove.
            }
            Ok(())
        }
        async fn finish_rebuild(&self, _: &str) -> Result<(), InfraError> {
            self.check()
        }
        async fn abort_rebuild(&self, _: &str) -> Result<(), InfraError> {
            *self.aborted.lock().unwrap() = true;
            Ok(())
        }
    }

    fn service(posts: &[PostDocument], engine: Engine) -> SearchService<Posts, Engine> {
        let rows = engine.rows.clone();
        for p in posts {
            rows.lock().unwrap().insert(p.id.clone(), p.clone());
        }
        SearchService::new(Posts(rows), engine)
    }

    #[tokio::test]
    async fn a_post_is_indexed_from_its_current_state_and_removed_once_deleted() {
        // given
        let svc = service(&[doc("p1")], Engine::default());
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
    async fn results_come_from_the_database_and_drop_deleted_posts() {
        // given: p2 was deleted, but its document is still in the index
        let svc = service(&[doc("p1"), doc("p2")], Engine::default());
        svc.rebuild().await.unwrap();
        svc.source.0.lock().unwrap().remove("p2");
        svc.source
            .0
            .lock()
            .unwrap()
            .get_mut("p1")
            .unwrap()
            .author_nickname = None;
        // when
        let page = svc.search("title", 0, 10).await.unwrap();
        // then
        assert_eq!(page.items.len(), 1);
        assert_eq!(page.items[0].author_nickname, None, "the current nickname");
        assert!(
            !svc.index.docs.lock().unwrap().contains_key("p2"),
            "stale document removed"
        );
    }

    #[tokio::test]
    async fn search_validates_the_query_and_pages() {
        let svc = service(&[doc("p1"), doc("p2")], Engine::default());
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
        let svc = service(
            &[],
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
        assert!(svc.rebuild().await.is_err());
    }

    #[tokio::test]
    async fn rebuild_copies_every_post_and_drops_one_deleted_meanwhile() {
        // given
        let posts: Vec<_> = (0..BATCH * 2 + 1)
            .map(|i| doc(&format!("p{i:04}")))
            .collect();
        let engine = Engine {
            delete_on_backfill: Some("p0003".into()),
            ..Engine::default()
        };
        let svc = service(&posts, engine);
        // when
        let written = svc.rebuild().await.unwrap();
        // then
        assert_eq!(written, BATCH * 2 + 1);
        let docs = svc.index.docs.lock().unwrap();
        assert_eq!(docs.len() as u64, BATCH * 2);
        assert!(!docs.contains_key("p0003"));
    }

    /// Fails to read the database after the rebuild began.
    struct Broken;

    impl PostSource for Broken {
        async fn post(&self, _: &str) -> Result<Option<PostDocument>, InfraError> {
            Ok(None)
        }
        async fn posts_after(
            &self,
            _: Option<&str>,
            _: u64,
        ) -> Result<Vec<PostDocument>, InfraError> {
            Err(InfraError("database down".into()))
        }
        async fn posts(&self, _: &[String]) -> Result<Vec<PostDocument>, InfraError> {
            Ok(Vec::new())
        }
    }

    #[tokio::test]
    async fn a_failed_rebuild_sends_writes_back() {
        let svc = SearchService::new(Broken, Engine::default());
        assert!(matches!(svc.rebuild().await, Err(AppError::Infra(_))));
        assert!(*svc.index.aborted.lock().unwrap());
    }
}
