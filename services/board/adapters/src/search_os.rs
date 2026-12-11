//! OpenSearch adapter of the search index, over its REST API. The same calls
//! work on Elasticsearch 7.10+ and on Amazon OpenSearch Service with
//! fine-grained access control (basic auth); request signing (SigV4) would be
//! another adapter behind the same port.
//!
//! Two aliases decouple the index from its name: searches read `<index>`,
//! writes go to `<index>-write`. A rebuild moves the write alias to a new
//! index first, backfills it, then moves the read alias and deletes the old
//! index, so no change is lost and searches never see a half-built index.

use std::fmt;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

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

/// Field mapping. `text` is the content without Markdown link targets;
/// `content` is kept as written for display only.
fn mappings() -> Value {
    json!({
        "dynamic": "strict",
        "properties": {
            "id": { "type": "keyword" },
            "authorId": { "type": "keyword" },
            "authorNickname": { "type": "keyword", "index": false },
            "title": { "type": "text", "analyzer": "korean" },
            "text": { "type": "text", "analyzer": "korean" },
            "content": { "type": "text", "index": false },
            "createdAt": { "type": "date", "format": "epoch_millis" }
        }
    })
}

/// The searchable text of Markdown: link and image targets dropped, their
/// labels kept.
pub fn searchable_text(markdown: &str) -> String {
    let mut out = String::with_capacity(markdown.len());
    let mut rest = markdown;
    while let Some(start) = rest.find("](") {
        out.push_str(&rest[..start]);
        let after = &rest[start + 2..];
        match after.find(')') {
            Some(end) => rest = &after[end + 1..],
            None => {
                rest = after;
                break;
            }
        }
    }
    out.push_str(rest);
    out.replace(['[', ']', '!', '#', '*', '_', '`', '>'], " ")
}

fn source(doc: &PostDocument) -> Value {
    json!({
        "id": doc.id,
        "authorId": doc.author_id,
        "authorNickname": doc.author_nickname,
        "title": doc.title,
        "text": searchable_text(&doc.content),
        "content": doc.content,
        "createdAt": doc.created_at_ms,
    })
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Hit {
    id: String,
    author_id: String,
    author_nickname: Option<String>,
    title: String,
    content: String,
    created_at: i64,
}

fn err(e: impl fmt::Display) -> InfraError {
    InfraError(e.to_string())
}

pub struct OpenSearchIndex {
    http: reqwest::Client,
    base: Url,
    username: String,
    password: Option<String>,
    read_alias: String,
    write_alias: String,
    analyzer: Analyzer,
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
        let http = reqwest::Client::builder()
            .timeout(Duration::from_millis(cfg.timeout_ms))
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
            Some(Body::NdJson(s)) => req
                .header(reqwest::header::CONTENT_TYPE, "application/x-ndjson")
                .body(s),
            None => req,
        };
        // The error text names the host, never the credentials.
        let res = req.send().await.map_err(|e| err(e.without_url()))?;
        let status = res.status();
        let text = res.text().await.map_err(|e| err(e.without_url()))?;
        let json = serde_json::from_str(&text).unwrap_or(Value::Null);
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
    /// exists. Safe to run from several instances at once.
    pub async fn ensure_ready(&self) -> Result<(), InfraError> {
        if self.ready.load(Ordering::Acquire) {
            return Ok(());
        }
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
        self.ready.store(true, Ordering::Release);
        Ok(())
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
        if res["errors"] != json!(true) {
            return Ok(());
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
        text: &str,
        from: u64,
        size: u64,
    ) -> Result<(Vec<PostDocument>, u64), InfraError> {
        self.ensure_ready().await?;
        let query = json!({
            "from": from,
            "size": size,
            "track_total_hits": true,
            "query": {
                "multi_match": {
                    "query": text,
                    "fields": ["title^2", "text"],
                    "operator": "and"
                }
            },
            "sort": ["_score", { "createdAt": "desc" }, { "id": "asc" }],
            "_source": ["id", "authorId", "authorNickname", "title", "content", "createdAt"]
        });
        let res = self
            .ok(
                Method::POST,
                &format!("{}/_search", self.read_alias),
                Some(Body::Json(query)),
            )
            .await?;
        let total = res["hits"]["total"]["value"].as_u64().unwrap_or(0);
        let docs = res["hits"]["hits"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|h| serde_json::from_value::<Hit>(h["_source"].clone()).map_err(err))
            .map(|hit| {
                hit.map(|h| PostDocument {
                    id: h.id,
                    author_id: h.author_id,
                    author_nickname: h.author_nickname,
                    title: h.title,
                    content: h.content,
                    created_at_ms: h.created_at,
                })
            })
            .collect::<Result<_, _>>()?;
        Ok((docs, total))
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
        let old = self.indexes_of(&self.write_alias).await?;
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
        .await?;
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
        // Every other index of this name, including ones a failed rebuild left.
        let all = self
            .ok(
                Method::GET,
                &format!("{}-*?expand_wildcards=open,closed", self.read_alias),
                None,
            )
            .await?;
        let stale: Vec<String> = all
            .as_object()
            .map(|m| m.keys().filter(|k| *k != index).cloned().collect())
            .unwrap_or_default();
        for name in stale {
            if name == self.write_alias {
                continue;
            }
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
        assert_eq!(searchable_text("a ](b"), "a b");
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
        let (hits, total) = index.search("고양이", 0, 10).await.unwrap();
        // then
        assert_eq!(total, 1);
        assert_eq!(hits[0].id, "p1");
        assert_eq!(hits[0].author_nickname.as_deref(), Some("kim"));
        assert!(
            hits[0].content.contains("cdn.example.com"),
            "content is kept as written"
        );
        assert_eq!(
            index.search("example", 0, 10).await.unwrap().1,
            0,
            "link targets are not searched"
        );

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
        let (hits, total) = index.search("고양이", 0, 10).await.unwrap();
        assert_eq!(total, 2);
        assert!(hits.iter().any(|h| h.id == "p3"));
        assert_eq!(index.search("강아지", 0, 10).await.unwrap().1, 0);
        assert_eq!(index.indexes_of(&name).await.unwrap(), vec![new.clone()]);
        assert_eq!(
            index.indexes_of(&format!("{name}-write")).await.unwrap(),
            vec![new.clone()]
        );
        index.ok(Method::DELETE, &new, None).await.unwrap();
    }

    #[test]
    fn each_analyzer_defines_the_korean_analyzer() {
        for a in [Analyzer::Nori, Analyzer::Icu, Analyzer::Standard] {
            let s = a.settings();
            assert_eq!(s["analysis"]["analyzer"]["korean"]["tokenizer"], "korean");
        }
    }
}
