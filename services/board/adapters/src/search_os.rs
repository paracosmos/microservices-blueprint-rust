//! OpenSearch adapter of the search index, over its REST API. The same calls
//! work on Elasticsearch 7.10+ and on Amazon OpenSearch Service with
//! fine-grained access control (basic auth); request signing (SigV4) would be
//! another adapter behind the same port.
//!
//! Two aliases decouple the index from its name: searches read `<index>`,
//! writes go to `<index>-write`. A rebuild moves the write alias to a new
//! index first, backfills it, then moves the read alias and deletes the old
//! index, so no change is lost and searches never see a half-built index.
//! Documents hold only what is searched and sorted on; results are read
//! from the database by id.

use std::fmt;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use blueprint_query::{PageRequest, Period, SearchText};
use board_application::InfraError;
use board_application::search::{PostDocument, SearchIndex};
use reqwest::{Method, StatusCode};
use serde::Deserialize;
use serde_json::{Value, json};
use url::Url;

/// `search` settings (APP__SEARCH__*). Off by default: the search endpoint
/// answers 503 and nothing is indexed.
#[derive(Clone, Deserialize)]
pub struct SearchConfig {
    #[serde(default)]
    pub enabled: bool,
    /// Cluster URL with credentials, `https://user:password@host:port`.
    /// Secret: APP__SEARCH__URL.
    #[serde(default)]
    pub url: String,
    /// Read alias; the write alias is `<index>-write`, the indexes
    /// `<index>-<n>`.
    pub index: String,
    pub analyzer: Analyzer,
    pub timeout_ms: u64,
}

impl fmt::Debug for SearchConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SearchConfig")
            .field("enabled", &self.enabled)
            .field("url", &"***")
            .field("index", &self.index)
            .field("analyzer", &self.analyzer)
            .field("timeout_ms", &self.timeout_ms)
            .finish()
    }
}

/// How Korean text is split into words.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Analyzer {
    /// Korean morphological analysis (the `analysis-nori` plugin).
    Nori,
    /// Unicode word boundaries (the `analysis-icu` plugin), for hosts
    /// without nori. Compromise: no morphology, so particles stay attached.
    Icu,
    /// Built in everywhere: words, plus overlapping two-character pieces
    /// of CJK text. Compromise: matches more loosely.
    Standard,
}

impl Analyzer {
    /// Index settings that define the `korean` analyzer.
    fn settings(self) -> Value {
        let (tokenizer, filters) = match self {
            Self::Nori => (
                json!({ "type": "nori_tokenizer", "decompound_mode": "mixed" }),
                json!(["nori_part_of_speech", "nori_readingform", "lowercase"]),
            ),
            Self::Icu => (json!({ "type": "icu_tokenizer" }), json!(["icu_folding"])),
            Self::Standard => (
                json!({ "type": "standard" }),
                json!(["cjk_width", "lowercase", "cjk_bigram"]),
            ),
        };
        json!({
            // One shard is plenty for a board; a rebuild briefly needs two
            // (Aiven's free plan allows two). Replicas follow the node count.
            "number_of_shards": 1,
            "auto_expand_replicas": "0-1",
            "analysis": {
                "tokenizer": { "korean": tokenizer },
                "analyzer": {
                    "korean": { "type": "custom", "tokenizer": "korean", "filter": filters }
                }
            }
        })
    }
}

/// Field mapping. `text` is the content without Markdown link targets.
fn mappings() -> Value {
    json!({
        "dynamic": "strict",
        "properties": {
            "id": { "type": "keyword" },
            "title": { "type": "text", "analyzer": "korean" },
            "text": { "type": "text", "analyzer": "korean" },
            "createdAt": { "type": "date", "format": "epoch_millis" }
        }
    })
}

/// The searchable text of Markdown: link and image targets (`](url)`, no
/// spaces) dropped, their labels kept.
pub fn searchable_text(markdown: &str) -> String {
    let mut out = String::with_capacity(markdown.len());
    let mut rest = markdown;
    while let Some(start) = rest.find("](") {
        out.push_str(&rest[..start]);
        let after = &rest[start + 2..];
        let target = after.find(|c: char| c == ')' || c.is_whitespace());
        match target {
            Some(end) if after[end..].starts_with(')') => rest = &after[end + 1..],
            _ => {
                out.push(' ');
                rest = after;
            }
        }
    }
    out.push_str(rest);
    out.replace(['[', ']', '!', '#', '*', '_', '`', '>'], " ")
}

fn source(doc: &PostDocument) -> Value {
    json!({
        "id": doc.id,
        "title": doc.title,
        "text": searchable_text(&doc.content),
        "createdAt": doc.created_at_ms,
    })
}

/// `<alias>-<digits>`: an index this adapter created.
fn owned_index(alias: &str, name: &str) -> bool {
    name.strip_prefix(alias)
        .and_then(|rest| rest.strip_prefix('-'))
        .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
}

fn err(e: impl fmt::Display) -> InfraError {
    InfraError(e.to_string())
}

/// Least deadline of a bulk request, a rebuild batch included.
const BULK_TIMEOUT: Duration = Duration::from_secs(60);

pub struct OpenSearchIndex {
    http: reqwest::Client,
    base: Url,
    username: String,
    password: Option<String>,
    read_alias: String,
    write_alias: String,
    analyzer: Analyzer,
    /// Whole-call deadline of a request; bulk requests get at least [`BULK_TIMEOUT`].
    timeout: Duration,
    /// Set once the aliases are known to exist.
    ready: AtomicBool,
}

impl OpenSearchIndex {
    pub fn new(cfg: &SearchConfig) -> Result<Self, InfraError> {
        if cfg.url.trim().is_empty() {
            return Err(InfraError(
                "search is on (APP__SEARCH__ENABLED) but needs APP__SEARCH__URL".into(),
            ));
        }
        let mut base = Url::parse(cfg.url.trim()).map_err(|e| err(format!("search url: {e}")))?;
        let username = decode(base.username());
        let password = base.password().map(decode);
        // Credentials go in the Authorization header, never in logged URLs.
        let _ = base.set_username("");
        let _ = base.set_password(None);
        let local = matches!(base.host_str(), Some("localhost" | "127.0.0.1" | "[::1]"));
        if base.scheme() == "http" && !username.is_empty() && !local {
            tracing::warn!("APP__SEARCH__URL sends credentials over plain http; use https");
        }
        // The engine API never redirects; following one could send the credentials elsewhere.
        let http = reqwest::Client::builder()
            .timeout(Duration::from_millis(cfg.timeout_ms))
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(err)?;
        Ok(Self {
            http,
            base,
            username,
            password,
            read_alias: cfg.index.clone(),
            write_alias: format!("{}-write", cfg.index),
            analyzer: cfg.analyzer,
            timeout: Duration::from_millis(cfg.timeout_ms),
            ready: AtomicBool::new(false),
        })
    }

    /// Sends a request and returns the status and JSON body.
    async fn call(
        &self,
        method: Method,
        path: &str,
        body: Option<Body>,
    ) -> Result<(StatusCode, Value), InfraError> {
        let url = self.base.join(path).map_err(err)?;
        let mut req = self.http.request(method, url);
        if !self.username.is_empty() {
            req = req.basic_auth(&self.username, self.password.as_deref());
        }
        req = match body {
            Some(Body::Json(v)) => req.json(&v),
            // A bulk request carries up to a rebuild batch of posts: it gets
            // longer than a search to upload and analyze.
            Some(Body::NdJson(s)) => req
                .header(reqwest::header::CONTENT_TYPE, "application/x-ndjson")
                .timeout(self.timeout.max(BULK_TIMEOUT))
                .body(s),
            None => req,
        };
        // The error text names the host, never the credentials.
        let res = req.send().await.map_err(|e| err(e.without_url()))?;
        let status = res.status();
        let text = res.text().await.map_err(|e| err(e.without_url()))?;
        let json = match serde_json::from_str(&text) {
            Ok(json) => json,
            // HEAD has no body; another success without JSON is not the engine.
            Err(_) if text.is_empty() => Value::Null,
            Err(_) if status.is_success() => {
                return Err(InfraError(format!(
                    "search engine answered {status} without JSON; check APP__SEARCH__URL"
                )));
            }
            Err(_) => Value::Null,
        };
        Ok((status, json))
    }

    /// Like [`Self::call`], but any status other than 2xx is an error.
    async fn ok(
        &self,
        method: Method,
        path: &str,
        body: Option<Body>,
    ) -> Result<Value, InfraError> {
        let (status, json) = self.call(method, path, body).await?;
        if status.is_success() {
            Ok(json)
        } else {
            Err(InfraError(format!(
                "search engine answered {status}: {}",
                reason(&json)
            )))
        }
    }

    /// Creates the first index with both aliases unless the read alias
    /// exists, and puts back a missing write alias. Safe to run from several
    /// instances at once.
    pub async fn ensure_ready(&self) -> Result<(), InfraError> {
        if self.ready.load(Ordering::Acquire) {
            return Ok(());
        }
        self.ensure_read_alias().await?;
        let (status, _) = self
            .call(Method::HEAD, &format!("_alias/{}", self.write_alias), None)
            .await?;
        if status == StatusCode::NOT_FOUND {
            let read = self.indexes_of(&self.read_alias).await?;
            let [index] = read.as_slice() else {
                return Err(InfraError(format!(
                    "{} has no single index to write to",
                    self.read_alias
                )));
            };
            tracing::warn!(%index, "search write alias was missing; put back");
            self.move_write_alias(index).await?;
        } else if !status.is_success() {
            return Err(InfraError(format!("search engine answered {status}")));
        }
        self.ready.store(true, Ordering::Release);
        Ok(())
    }

    async fn ensure_read_alias(&self) -> Result<(), InfraError> {
        let (status, _) = self
            .call(Method::HEAD, &format!("_alias/{}", self.read_alias), None)
            .await?;
        if status == StatusCode::NOT_FOUND {
            let first = format!("{}-1", self.read_alias);
            let body = self.index_body(json!({
                &self.read_alias: {},
                &self.write_alias: { "is_write_index": true }
            }));
            let (status, json) = self
                .call(Method::PUT, &first, Some(Body::Json(body)))
                .await?;
            let raced = json["error"]["type"] == "resource_already_exists_exception";
            if !status.is_success() && !raced {
                return Err(InfraError(format!(
                    "creating {first}: {status}: {}",
                    reason(&json)
                )));
            }
        } else if !status.is_success() {
            return Err(InfraError(format!("search engine answered {status}")));
        }
        Ok(())
    }

    /// Points the write alias at `index` alone, in one atomic step.
    async fn move_write_alias(&self, index: &str) -> Result<(), InfraError> {
        let (status, json) = self
            .call(Method::GET, &format!("_alias/{}", self.write_alias), None)
            .await?;
        let old: Vec<String> = if status.is_success() {
            json.as_object()
                .map(|m| m.keys().cloned().collect())
                .unwrap_or_default()
        } else {
            Vec::new()
        };
        let mut actions: Vec<Value> = old
            .iter()
            .map(|i| json!({ "remove": { "index": i, "alias": self.write_alias } }))
            .collect();
        actions.push(json!({ "add": {
            "index": index, "alias": self.write_alias, "is_write_index": true
        } }));
        self.ok(
            Method::POST,
            "_aliases",
            Some(Body::Json(json!({ "actions": actions }))),
        )
        .await
        .map(|_| ())
    }

    fn index_body(&self, aliases: Value) -> Value {
        json!({
            "settings": self.analyzer.settings(),
            "mappings": mappings(),
            "aliases": aliases,
        })
    }

    /// Sends a `_bulk` request to the write alias. `op` is `index`, `create`
    /// or `delete`; `create` skips documents that exist.
    async fn bulk(&self, op: &str, lines: Vec<(String, Option<Value>)>) -> Result<(), InfraError> {
        if lines.is_empty() {
            return Ok(());
        }
        self.ensure_ready().await?;
        let mut body = String::new();
        for (id, doc) in lines {
            body.push_str(&json!({ op: { "_index": self.write_alias, "_id": id } }).to_string());
            body.push('\n');
            if let Some(doc) = doc {
                body.push_str(&doc.to_string());
                body.push('\n');
            }
        }
        let res = self
            .ok(
                Method::POST,
                "_bulk?require_alias=true",
                Some(Body::NdJson(body)),
            )
            .await?;
        match res["errors"].as_bool() {
            Some(false) => return Ok(()),
            Some(true) => {}
            None => return Err(InfraError("bulk answer without errors flag".into())),
        }
        let failed = res["items"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|item| item.get(op))
            .find(|r| {
                let status = r["status"].as_u64().unwrap_or(500);
                // An existing document on create, a missing one on delete: fine.
                status >= 300
                    && !(status == 409 && op == "create")
                    && !(status == 404 && op == "delete")
            });
        match failed {
            Some(r) => Err(InfraError(format!("bulk {op} failed: {}", reason(r)))),
            None => Ok(()),
        }
    }

    /// Index names behind `alias`.
    async fn indexes_of(&self, alias: &str) -> Result<Vec<String>, InfraError> {
        let res = self
            .ok(Method::GET, &format!("_alias/{alias}"), None)
            .await?;
        Ok(res
            .as_object()
            .map(|m| m.keys().cloned().collect())
            .unwrap_or_default())
    }
}

enum Body {
    Json(Value),
    NdJson(String),
}

/// The engine's reason for an error, without the request.
fn reason(json: &Value) -> String {
    json["error"]["reason"]
        .as_str()
        .or_else(|| json["error"]["type"].as_str())
        .or_else(|| json["error"].as_str())
        .unwrap_or("no reason given")
        .to_string()
}

fn decode(s: &str) -> String {
    url::form_urlencoded::parse(format!("x={}", s.replace('+', "%2B")).as_bytes())
        .next()
        .map(|(_, v)| v.into_owned())
        .unwrap_or_default()
}

impl SearchIndex for OpenSearchIndex {
    async fn upsert(&self, docs: &[PostDocument]) -> Result<(), InfraError> {
        let lines = docs
            .iter()
            .map(|d| (d.id.clone(), Some(source(d))))
            .collect();
        self.bulk("index", lines).await
    }

    async fn remove(&self, ids: &[String]) -> Result<(), InfraError> {
        let lines = ids.iter().map(|id| (id.clone(), None)).collect();
        self.bulk("delete", lines).await
    }

    async fn search(
        &self,
        text: &SearchText,
        page: &PageRequest,
        period: &Period,
    ) -> Result<(Vec<String>, u64), InfraError> {
        self.ensure_ready().await?;
        let mut created = serde_json::Map::new();
        if let Some(start) = period.start_ms() {
            created.insert("gte".into(), start.into());
        }
        if let Some(end) = period.end_ms() {
            created.insert("lt".into(), end.into());
        }
        let query = json!({
            "from": page.offset(),
            "size": page.limit(),
            // Counting stops here: exact totals beyond it cost the engine.
            "track_total_hits": 10_000,
            "query": {
                "bool": {
                    "must": { "multi_match": {
                        "query": text.as_str(),
                        "fields": ["title^2", "text"],
                        "operator": "and"
                    } },
                    // A filter does not change the score; without bounds it matches all.
                    "filter": { "range": { "createdAt": created } }
                }
            },
            "sort": ["_score", { "createdAt": "desc" }, { "id": "asc" }],
            "_source": false
        });
        let res = self
            .ok(
                Method::POST,
                &format!("{}/_search", self.read_alias),
                Some(Body::Json(query)),
            )
            .await?;
        let total = res["hits"]["total"]["value"]
            .as_u64()
            .ok_or_else(|| InfraError("search answer without a total".into()))?;
        let ids = res["hits"]["hits"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|h| h["_id"].as_str().map(str::to_string))
            .collect();
        Ok((ids, total))
    }

    async fn begin_rebuild(&self) -> Result<String, InfraError> {
        self.ensure_ready().await?;
        let index = format!(
            "{}-{}",
            self.read_alias,
            time::OffsetDateTime::now_utc().unix_timestamp_nanos() / 1_000_000
        );
        self.ok(
            Method::PUT,
            &index,
            Some(Body::Json(self.index_body(json!({})))),
        )
        .await?;
        self.move_write_alias(&index).await?;
        Ok(index)
    }

    async fn backfill(&self, docs: &[PostDocument]) -> Result<(), InfraError> {
        let lines = docs
            .iter()
            .map(|d| (d.id.clone(), Some(source(d))))
            .collect();
        self.bulk("create", lines).await
    }

    async fn finish_rebuild(&self, index: &str) -> Result<(), InfraError> {
        let old = self.indexes_of(&self.read_alias).await?;
        let mut actions: Vec<Value> = old
            .iter()
            .map(|i| json!({ "remove": { "index": i, "alias": self.read_alias } }))
            .collect();
        actions.push(json!({ "add": { "index": index, "alias": self.read_alias } }));
        self.ok(
            Method::POST,
            "_aliases",
            Some(Body::Json(json!({ "actions": actions }))),
        )
        .await?;
        // The rebuild took effect; a leftover index is only space.
        if let Err(e) = self.delete_stale(index).await {
            tracing::warn!(error = %e.0, "old search indexes were not deleted");
        }
        Ok(())
    }

    async fn abort_rebuild(&self, index: &str) -> Result<(), InfraError> {
        let read = self.indexes_of(&self.read_alias).await?;
        if let [current] = read.as_slice() {
            self.move_write_alias(current).await?;
        }
        if owned_index(&self.read_alias, index) && !read.iter().any(|i| i == index) {
            self.ok(Method::DELETE, index, None).await?;
        }
        Ok(())
    }
}

impl OpenSearchIndex {
    /// Deletes this adapter's indexes (`<index>-<digits>`) other than `keep`
    /// that no alias points at, such as ones a failed rebuild left.
    async fn delete_stale(&self, keep: &str) -> Result<(), InfraError> {
        let all = self
            .ok(
                Method::GET,
                &format!("{}-*?expand_wildcards=open,closed", self.read_alias),
                None,
            )
            .await?;
        let stale: Vec<String> = all
            .as_object()
            .map(|m| {
                m.iter()
                    .filter(|(name, meta)| {
                        *name != keep
                            && owned_index(&self.read_alias, name)
                            && meta["aliases"].as_object().is_none_or(|a| a.is_empty())
                    })
                    .map(|(name, _)| name.clone())
                    .collect()
            })
            .unwrap_or_default();
        for name in stale {
            self.ok(Method::DELETE, &name, None).await?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn markdown_links_and_images_keep_their_labels_only() {
        let text = searchable_text(
            "# 제목\n![고양이](https://x.io/a.png) and [docs](https://d.io/p?q=1) **bold**",
        );
        assert!(text.contains("고양이") && text.contains("docs") && text.contains("bold"));
        assert!(!text.contains("x.io") && !text.contains("d.io"));
        assert_eq!(searchable_text("a ](b"), "a  b");
        assert_eq!(
            searchable_text("[x](not a link) y"),
            " x not a link) y",
            "a target with spaces is text"
        );
    }

    #[test]
    fn credentials_leave_the_url_and_debug_output() {
        let cfg = SearchConfig {
            enabled: true,
            url: "https://avnadmin:p%40ss+1@search.example.com:12345".into(),
            index: "posts".into(),
            analyzer: Analyzer::Icu,
            timeout_ms: 1000,
        };
        let index = OpenSearchIndex::new(&cfg).unwrap();
        assert_eq!(index.base.as_str(), "https://search.example.com:12345/");
        assert_eq!(index.username, "avnadmin");
        assert_eq!(index.password.as_deref(), Some("p@ss+1"));
        assert!(!format!("{cfg:?}").contains("p%40ss"));
        let missing = SearchConfig {
            url: " ".into(),
            ..cfg
        };
        assert!(OpenSearchIndex::new(&missing).is_err());
    }

    fn doc(id: &str, title: &str, content: &str) -> PostDocument {
        PostDocument {
            id: id.into(),
            author_id: "a".into(),
            author_nickname: Some("kim".into()),
            title: title.into(),
            content: content.into(),
            created_at_ms: 1_700_000_000_000,
        }
    }

    async fn find(index: &OpenSearchIndex, text: &str) -> Result<(Vec<String>, u64), InfraError> {
        let text = SearchText::parse(text).unwrap();
        index
            .search(&text, &PageRequest::default(), &Period::default())
            .await
    }

    /// Runs against a real engine when TEST_OPENSEARCH_URL is set, with the
    /// analyzer in TEST_OPENSEARCH_ANALYZER (default standard).
    #[tokio::test]
    async fn index_search_and_rebuild_on_a_real_engine() {
        let Ok(url) = std::env::var("TEST_OPENSEARCH_URL") else {
            eprintln!("TEST_OPENSEARCH_URL not set: skipped");
            return;
        };
        let analyzer = match std::env::var("TEST_OPENSEARCH_ANALYZER").as_deref() {
            Ok("nori") => Analyzer::Nori,
            Ok("icu") => Analyzer::Icu,
            _ => Analyzer::Standard,
        };
        let name = format!("test-posts-{}", uuid::Uuid::now_v7().simple());
        let cfg = SearchConfig {
            enabled: true,
            url,
            index: name.clone(),
            analyzer,
            timeout_ms: 10_000,
        };
        let index = OpenSearchIndex::new(&cfg).unwrap();
        let refresh = || async {
            index
                .ok(Method::POST, &format!("{name}/_refresh"), None)
                .await
                .unwrap();
        };
        // given
        index.ensure_ready().await.unwrap();
        index
            .upsert(&[
                doc(
                    "p1",
                    "고양이 사진",
                    "우리 집 고양이를 소개합니다 ![사진](https://cdn.example.com/cat.png)",
                ),
                doc("p2", "강아지", "산책을 좋아하는 강아지"),
            ])
            .await
            .unwrap();
        refresh().await;
        // when
        let (hits, total) = find(&index, "고양이").await.unwrap();
        // then
        assert_eq!((hits, total), (vec!["p1".to_string()], 1));
        assert_eq!(
            find(&index, "example").await.unwrap().1,
            0,
            "link targets are not searched"
        );

        // 2023-11-14T22:13:20Z is when both posts were created; p0 and p9 sit on the day's edges.
        let at = |id: &str, created_at_ms: i64| PostDocument {
            created_at_ms,
            ..doc(id, "거북이", "느린 거북이")
        };
        index
            .upsert(&[at("p0", 1_699_920_000_000), at("p9", 1_700_006_400_000)])
            .await
            .unwrap();
        refresh().await;
        for (from, to, want) in [
            (Some("2023-11-14"), Some("2023-11-14"), vec!["p0"]),
            (Some("2023-11-15"), None, vec!["p9"]),
            (None, Some("2023-11-13"), vec![]),
            (None, None, vec!["p9", "p0"]),
        ] {
            let (hits, total) = index
                .search(
                    &SearchText::parse("거북이").unwrap(),
                    &PageRequest::default(),
                    &Period::parse(from, to).unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(hits, want, "{from:?} {to:?}");
            assert_eq!(total, want.len() as u64);
        }

        // when: a rebuild keeps a write made while it runs
        let new = index.begin_rebuild().await.unwrap();
        index
            .upsert(&[doc("p3", "고양이 간식", "새 글")])
            .await
            .unwrap();
        index
            .backfill(&[
                doc("p1", "고양이 사진", "오래된 사본"),
                doc("p2", "강아지", "산책"),
            ])
            .await
            .unwrap();
        index.finish_rebuild(&new).await.unwrap();
        index
            .remove(&["p2".to_string(), "missing".to_string()])
            .await
            .unwrap();
        refresh().await;
        // then
        let (hits, total) = find(&index, "고양이").await.unwrap();
        assert_eq!(total, 2);
        assert!(hits.iter().any(|h| h == "p3"));
        assert_eq!(find(&index, "강아지").await.unwrap().1, 0);
        assert_eq!(index.indexes_of(&name).await.unwrap(), vec![new.clone()]);
        assert_eq!(
            index.indexes_of(&format!("{name}-write")).await.unwrap(),
            vec![new.clone()]
        );

        // when: a rebuild that fails gives the writes back; another index of the same prefix stays
        let foreign = format!("{name}-archive");
        index.ok(Method::PUT, &foreign, None).await.unwrap();
        let abandoned = index.begin_rebuild().await.unwrap();
        index.abort_rebuild(&abandoned).await.unwrap();
        // then
        assert_eq!(
            index.indexes_of(&format!("{name}-write")).await.unwrap(),
            vec![new.clone()]
        );
        assert_eq!(
            index.call(Method::HEAD, &abandoned, None).await.unwrap().0,
            StatusCode::NOT_FOUND
        );

        // when: a lost write alias is put back by a fresh instance
        index
            .ok(Method::DELETE, &format!("{new}/_alias/{name}-write"), None)
            .await
            .unwrap();
        let fresh = OpenSearchIndex::new(&cfg).unwrap();
        fresh.ensure_ready().await.unwrap();
        // then
        assert_eq!(
            fresh.indexes_of(&format!("{name}-write")).await.unwrap(),
            vec![new.clone()]
        );
        let again = fresh.begin_rebuild().await.unwrap();
        fresh.finish_rebuild(&again).await.unwrap();
        assert_eq!(
            index.call(Method::HEAD, &foreign, None).await.unwrap().0,
            StatusCode::OK
        );
        for i in [again, foreign] {
            index.ok(Method::DELETE, &i, None).await.unwrap();
        }
    }

    #[test]
    fn only_numbered_indexes_are_owned() {
        assert!(owned_index("posts", "posts-1"));
        assert!(owned_index("posts", "posts-1765432100000"));
        for other in [
            "posts",
            "posts-",
            "posts-archive",
            "posts-staging-1",
            "postsx-1",
        ] {
            assert!(!owned_index("posts", other), "{other}");
        }
    }

    #[test]
    fn each_analyzer_defines_the_korean_analyzer() {
        for a in [Analyzer::Nori, Analyzer::Icu, Analyzer::Standard] {
            let s = a.settings();
            assert_eq!(s["analysis"]["analyzer"]["korean"]["tokenizer"], "korean");
        }
    }
}
