use crate::error::ConnectorError;
use crate::http::{Egress, HttpClient};
use crate::ingest::{self, OutputFormat};
use crate::item::{
    shared_item_fields, AuthHint, AuthKind, ChangeType, Description, FieldDescription, FieldType,
    GetError, GetErrorClass, Item, ItemsBatch, ItemsPage, KindDescription, Listing, Party, Shape,
    StopReason, DAY_S,
};
use crate::utils::structured_result_with_text;
use crate::{auth::AuthDetails, Connector};
use async_trait::async_trait;
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
use feed_rs::parser;
use rmcp::model::*;
use scraper::{Html, Selector};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::borrow::Cow;
use std::io::Cursor;
use std::sync::Arc;

#[derive(Debug, Deserialize)]
struct GetFeedArgs {
    url: String,
    limit: Option<usize>,
    #[serde(default)]
    output_format: OutputFormat,
}

#[derive(Debug, Deserialize)]
struct ListEntriesArgs {
    url: String,
    limit: Option<usize>,
    #[serde(default)]
    cursor: Option<String>,
    #[serde(default)]
    output_format: OutputFormat,
}

#[derive(Debug, Deserialize)]
struct SearchFeedArgs {
    url: String,
    query: String,
    limit: Option<usize>,
    #[serde(default)]
    cursor: Option<String>,
    #[serde(default)]
    output_format: OutputFormat,
}

#[derive(Debug, Deserialize)]
struct DiscoverFeedsArgs {
    url: String,
}

#[derive(Debug, Deserialize)]
struct GetEntryArgs {
    url: String,
    #[serde(default)]
    item_ref: Option<String>,
    #[serde(default)]
    item_refs: Vec<String>,
}

/// The most keys one `get_entry` call takes.
const GET_BATCH_MAX: u32 = 50;

/// A page position and nothing else: where the next page starts in the feed's current window.
/// It is never a list of seen ids.
#[derive(Debug, Serialize, Deserialize, Clone)]
struct RssCursor {
    url: String,
    query: Option<String>,
    offset: usize,
}

pub struct RssConnector {
    client: HttpClient,
}

/// A failed feed read, classified for a typed list page.
#[derive(Debug)]
struct FeedFailure {
    class: GetErrorClass,
    retry_after_s: Option<u64>,
    code: &'static str,
    message: String,
    source: Option<ConnectorError>,
}

impl FeedFailure {
    fn to_error(&self) -> GetError {
        GetError {
            class: self.class,
            retry_after_s: self.retry_after_s,
            code: Some(self.code.to_string()),
            message: Some(self.message.clone()),
        }
    }

    fn into_connector_error(self) -> ConnectorError {
        match self.source {
            Some(error) => error,
            None => ConnectorError::Other(self.message),
        }
    }
}

/// 429 is `rate_limited` (with `Retry-After` seconds when given), 408 and 5xx are `transient`,
/// any other non-success status is `permanent`.
fn classify_status(status: u16, retry_after_s: Option<u64>) -> (GetErrorClass, Option<u64>) {
    match status {
        429 => (GetErrorClass::RateLimited, retry_after_s),
        408 | 500..=599 => (GetErrorClass::Transient, retry_after_s),
        _ => (GetErrorClass::Permanent, None),
    }
}

impl RssConnector {
    pub async fn new(auth: AuthDetails) -> Result<Self, ConnectorError> {
        Ok(Self {
            client: HttpClient::new(Egress::from_auth(&auth)?, |b| {
                b.user_agent("rzn-tools-rss-connector/0.1.0")
            })?,
        })
    }

    async fn fetch_feed(&self, url: &str) -> Result<feed_rs::model::Feed, FeedFailure> {
        let response = self.client.get(url).send().await.map_err(|e| {
            let class = if e.is_timeout() || e.is_connect() || e.is_request() || e.is_body() {
                GetErrorClass::Transient
            } else {
                GetErrorClass::Permanent
            };
            FeedFailure {
                class,
                retry_after_s: None,
                code: "transport",
                message: format!("feed request failed: {e}"),
                source: Some(ConnectorError::HttpRequest(e)),
            }
        })?;

        let status = response.status();
        if !status.is_success() {
            let retry_after_s = response
                .headers()
                .get(reqwest::header::RETRY_AFTER)
                .and_then(|v| v.to_str().ok())
                .and_then(|v| v.trim().parse::<u64>().ok());
            let (class, retry_after_s) = classify_status(status.as_u16(), retry_after_s);
            return Err(FeedFailure {
                class,
                retry_after_s,
                code: "http_status",
                message: format!("Failed to fetch feed: {status}"),
                source: None,
            });
        }

        let bytes = response.bytes().await.map_err(|e| FeedFailure {
            class: GetErrorClass::Transient,
            retry_after_s: None,
            code: "transport",
            message: format!("feed body failed: {e}"),
            source: Some(ConnectorError::HttpRequest(e)),
        })?;
        parse_feed(&bytes).map_err(|message| FeedFailure {
            class: GetErrorClass::Permanent,
            retry_after_s: None,
            code: "parse",
            message,
            source: None,
        })
    }
}

/// Parse a feed without letting the parser invent ids: an entry with no GUID/Atom id keeps an
/// empty id, so the key rules below decide (the parser's fallback hashes the title or draws a
/// random UUID, neither of which is stable).
fn parse_feed(bytes: &[u8]) -> Result<feed_rs::model::Feed, String> {
    let mut feed = parser::Builder::new()
        .id_generator(|_, _, _| String::new())
        .build()
        .parse(Cursor::new(bytes))
        .map_err(|e| format!("Failed to parse feed: {e}"))?;
    // feed-rs overwrites every RSS 2.0 entry's `updated` with the channel's lastBuildDate, a
    // value that moves on every rebuild and belongs to no entry. That is no change marker:
    // drop it, so an RSS 2.0 entry has a marker only when the feed gives none of its own.
    if feed.feed_type == feed_rs::model::FeedType::RSS2 {
        for entry in &mut feed.entries {
            entry.updated = None;
        }
    }
    Ok(feed)
}

fn b64(value: &str) -> String {
    URL_SAFE_NO_PAD.encode(value.as_bytes())
}

/// The key of an entry: its GUID/Atom id (`rss:entry:<b64>`), else its link (`rss:link:<b64>`),
/// else a hash of stable content only (`rss:hash:<hex>`: title, author names, published date).
/// Never position, fetch time or feed order. The key carries no feed URL: the source is bound
/// to the feed, and a moved feed keeps its keys.
fn rss_item_ref(entry: &feed_rs::model::Entry) -> String {
    let id = entry.id.trim();
    if !id.is_empty() {
        return format!("rss:entry:{}", b64(id));
    }
    if let Some(link) = entry
        .links
        .iter()
        .map(|l| l.href.trim())
        .find(|h| !h.is_empty())
    {
        return format!("rss:link:{}", b64(link));
    }
    let mut hasher = Sha256::new();
    hasher.update(
        entry
            .title
            .as_ref()
            .map(|t| t.content.trim())
            .unwrap_or_default()
            .as_bytes(),
    );
    for author in &entry.authors {
        hasher.update([0]);
        hasher.update(author.name.trim().as_bytes());
    }
    hasher.update([1]);
    if let Some(published) = entry.published {
        hasher.update(published.to_rfc3339().as_bytes());
    }
    let digest = hasher.finalize();
    let hex: String = digest.iter().take(16).map(|b| format!("{b:02x}")).collect();
    format!("rss:hash:{hex}")
}

fn audio_enclosure(url: &str, media_type: Option<&str>) -> bool {
    if let Some(kind) = media_type.filter(|kind| !kind.trim().is_empty()) {
        return kind
            .split_once('/')
            .is_some_and(|(top, sub)| top.trim().eq_ignore_ascii_case("audio") && !sub.is_empty());
    }
    url.split(['?', '#'])
        .next()
        .and_then(|path| path.rsplit('/').next())
        .and_then(|name| name.rsplit_once('.'))
        .is_some_and(|(_, ext)| {
            matches!(
                ext.to_ascii_lowercase().as_str(),
                "mp3" | "m4a" | "aac" | "ogg" | "oga" | "opus" | "wav" | "flac"
            )
        })
}

fn missing_transcript(entry: &feed_rs::model::Entry) -> bool {
    // feed-rs folds RSS enclosures into Media RSS content. Only inline media:text
    // supplies captions; a transcript URL or a long description does not.
    let audio = entry.media.iter().any(|media| {
        media.content.iter().any(|content| {
            content.url.as_ref().is_some_and(|url| {
                audio_enclosure(
                    url.as_str(),
                    content.content_type.as_ref().map(|t| t.as_ref()),
                )
            })
        })
    }) || entry.links.iter().any(|link| {
        link.rel.as_deref() == Some("enclosure")
            && audio_enclosure(&link.href, link.media_type.as_deref())
    });
    audio
        && !entry
            .media
            .iter()
            .flat_map(|m| &m.texts)
            .any(|t| !t.text.content.trim().is_empty())
}

/// A whole item: the entry's content (or summary) inline as its document, so a listing needs no
/// second read. `published_at` only from a real published date; the marker only from a real
/// `updated` value. Neither is ever filled from the other or from the clock.
fn rss_item_from_entry(entry: &feed_rs::model::Entry, feed_url: &str) -> Item {
    let url = entry
        .links
        .first()
        .map(|l| l.href.clone())
        .unwrap_or_else(|| feed_url.to_string());
    let feed_host = url::Url::parse(feed_url)
        .ok()
        .and_then(|u| u.host_str().map(str::to_string))
        .unwrap_or_else(|| feed_url.to_string());
    let feed = Party::named(feed_host).with_url(feed_url);
    let author = entry
        .authors
        .first()
        .map(|a| Party::named(a.name.clone()))
        .unwrap_or_else(|| feed.clone());
    let summary = entry.summary.as_ref().map(|s| s.content.clone());
    let content = entry
        .content
        .as_ref()
        .and_then(|c| c.body.clone())
        .unwrap_or_default();
    let title = entry
        .title
        .as_ref()
        .map(|t| t.content.clone())
        .unwrap_or_default();

    let mut item = Item::new(rss_item_ref(entry), "entry", url.clone())
        .public()
        .with_title(title.clone())
        .with_author(author)
        .with_published_at(entry.published.map(|d| d.to_rfc3339()))
        .with_published_in(feed)
        .with_marker(entry.updated.map(|d| d.to_rfc3339()))
        .with_fields(json!({
            "summary": summary,
            "authors": entry.authors.iter().map(|a| a.name.clone()).collect::<Vec<_>>(),
        }));
    if missing_transcript(entry) {
        item.fields
            .insert("captions".into(), json!("description_only"));
    }
    // The described shape is a document: the body rides inline as bytes for the file reader,
    // never as blocks beside it. An entry with no body is still whole: its title is its text.
    let (body, media_type) = if !content.trim().is_empty() {
        (content, "text/html")
    } else if let Some(summary) = summary.filter(|s| !s.trim().is_empty()) {
        (summary, "text/html")
    } else if !title.trim().is_empty() {
        (title, "text/plain")
    } else {
        (url.clone(), "text/plain")
    };
    let sha256: String = {
        use sha2::{Digest, Sha256};
        Sha256::digest(body.as_bytes())
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect()
    };
    item.document = Some(crate::item::DocumentRef {
        uri: url,
        media_type: media_type.to_string(),
        sha256: Some(sha256),
        content_base64: Some({
            use base64::Engine as _;
            base64::engine::general_purpose::STANDARD.encode(body.as_bytes())
        }),
        ..Default::default()
    });
    item
}

fn description() -> Description {
    let mut fields = shared_item_fields();
    fields.extend([
        FieldDescription::item("summary", FieldType::String),
        FieldDescription::item("captions", FieldType::String),
        FieldDescription::item("authors", FieldType::String).list(),
    ]);
    Description::new(
        "rss",
        vec![KindDescription {
            kind: "entry".to_string(),
            identity: "rss:entry:<base64url feed GUID/Atom id>; rss:link:<base64url link> without an id; rss:hash:<hash of title, authors, published date> without either".to_string(),
            listing: Listing::Feed,
            // A feed shows entries appear and change; it can never show one removed.
            change_types: vec![ChangeType::Created, ChangeType::Edited],
            get_batch_max: GET_BATCH_MAX,
            scopes: vec!["url".to_string()],
            list_tool: "list_entries".to_string(),
            get_tool: "get_entry".to_string(),
            fields,
            shape: Some(Shape::Document),
            auth: Some(AuthHint {
                kind: AuthKind::Public,
                provider: None,
                scopes: Vec::new(),
            }),
            delta: None,
            // Every listing carries whole entries, so one feed request rechecks all of them; an
            // RSS 2.0 correction has no marker and is found only by comparing the content.
            recheck_interval_s: Some(DAY_S),
            rate: None,
            acl: Some(crate::item::AclScope::None),
        }],
    )
}

/// One page of a feed's current window, after `offset`. A short page continues; the end of the
/// window is `exhausted` (which says nothing about removal).
fn window_page(
    entries: &[&feed_rs::model::Entry],
    feed_url: &str,
    query: Option<&str>,
    offset: usize,
    page_size: usize,
) -> Result<ItemsPage, ConnectorError> {
    let items = entries
        .iter()
        .skip(offset)
        .take(page_size)
        .map(|e| rss_item_from_entry(e, feed_url))
        .collect::<Vec<_>>();
    let next_offset = offset.saturating_add(page_size);
    let next_cursor = if next_offset < entries.len() {
        Some(ingest::encode_cursor(&RssCursor {
            url: feed_url.to_string(),
            query: query.map(str::to_string),
            offset: next_offset,
        })?)
    } else {
        None
    };
    Ok(ItemsPage::new(items, next_cursor, Listing::Feed))
}

/// A list call that failed: a typed error page, with nothing read.
fn failed_page(failure: &FeedFailure) -> ItemsPage {
    ItemsPage::failed(Vec::new(), Listing::Feed, failure.to_error())
}

#[async_trait]
impl Connector for RssConnector {
    async fn set_auth_details(&mut self, details: AuthDetails) -> Result<(), ConnectorError> {
        self.client.apply_auth(&details)
    }

    fn name(&self) -> &'static str {
        "rss"
    }

    fn description(&self) -> &'static str {
        "Fetch and parse RSS/Atom feeds"
    }

    fn display_name(&self) -> &'static str {
        "RSS"
    }

    fn icon(&self) -> &'static str {
        "rss"
    }

    fn categories(&self) -> Vec<&'static str> {
        vec!["feeds", "news", "web"]
    }

    fn requires_auth(&self) -> bool {
        false
    }

    async fn list_tools(
        &self,
        _request: Option<PaginatedRequestParam>,
    ) -> Result<ListToolsResult, ConnectorError> {
        let tools = vec![
            Tool {
                name: Cow::Borrowed("get_feed"),
                title: None,
                description: Some(Cow::Borrowed(
                    "Fetch a feed (metadata + recent entries). Use when you have a feed URL. \
Example: url=\"https://www.nasa.gov/rss/dyn/breaking_news.rss\" limit=5.",
                )),
                input_schema: Arc::new(
                    json!({
                        "type": "object",
                        "properties": {
                            "url": {
                                "type": "string",
                                "description": "URL of the RSS/Atom feed"
                            },
                            "limit": {
                                "type": "integer",
                                "description": "Number of entries to return (default: 5)"
                            },
                            "output_format": {
                                "type": "string",
                                "enum": ["raw", "item_v2", "display_v1"],
                                "default": "raw",
                                "description": "Default raw. Use item_v2 for ingestion pipelines. Use display_v1 for UI-friendly output."
                            }
                        },
                        "required": ["url"],
                        "examples": [
                            { "description": "Fetch feed metadata", "input": { "url": "https://www.nasa.gov/rss/dyn/breaking_news.rss", "limit": 5 } }
                        ],
                        "_meta": {
                            "category": "read",
                            "tags": ["feeds", "rss"],
                            "auth_required": false,
                            "supports_output_format": true,
                            "supports_cursor": false
                        }
                    })
                    .as_object()
                    .expect("Schema object")
                    .clone(),
                ),
                output_schema: None,
                annotations: None,
                icons: None,
            },
            Tool {
                name: Cow::Borrowed("list_entries"),
                title: None,
                description: Some(Cow::Borrowed(
                    "List recent entries from a feed. Use when you don't need full metadata. \
Example: url=\"https://example.com/feed.xml\" limit=10.",
                )),
                input_schema: Arc::new(
                    json!({
                        "type": "object",
                        "properties": {
                            "url": {
                                "type": "string",
                                "description": "URL of the RSS/Atom feed"
                            },
                            "cursor": {
                                "type": ["string", "null"],
                                "description": "Opaque cursor from a previous normalized response."
                            },
                            "limit": {
                                "type": "integer",
                                "description": "Number of entries to return (default: 10)"
                            },
                            "output_format": {
                                "type": "string",
                                "enum": ["raw", "item_v2", "display_v1"],
                                "default": "raw",
                                "description": "Default raw. Use item_v2 for ingestion pipelines. Use display_v1 for UI-friendly output."
                            }
                        },
                        "required": ["url"],
                        "examples": [
                            { "description": "List entries", "input": { "url": "https://example.com/feed.xml", "limit": 10 } }
                        ],
                        "_meta": {
                            "category": "list",
                            "tags": ["feeds", "rss"],
                            "auth_required": false,
                            "supports_output_format": true,
                            "supports_cursor": true
                        }
                    })
                    .as_object()
                    .expect("Schema object")
                    .clone(),
                ),
                output_schema: None,
                annotations: None,
                icons: None,
            },
            Tool {
                name: Cow::Borrowed("search_feed"),
                title: None,
                description: Some(Cow::Borrowed(
                    "Search a feed's entries by keyword. Use when you have a feed URL and \
want matching items. Example: url=\"https://example.com/feed.xml\" query=\"rust\".",
                )),
                input_schema: Arc::new(
                    json!({
                        "type": "object",
                        "properties": {
                            "url": {
                                "type": "string",
                                "description": "URL of the RSS/Atom feed"
                            },
                            "query": {
                                "type": "string",
                                "description": "Keyword to search for in entry titles or summaries"
                            },
                            "cursor": {
                                "type": ["string", "null"],
                                "description": "Opaque cursor from a previous normalized response."
                            },
                            "limit": {
                                "type": "integer",
                                "description": "Number of matching entries to return (default: 10)"
                            },
                            "output_format": {
                                "type": "string",
                                "enum": ["raw", "item_v2", "display_v1"],
                                "default": "raw",
                                "description": "Default raw. Use item_v2 for ingestion pipelines. Use display_v1 for UI-friendly output."
                            }
                        },
                        "required": ["url", "query"],
                        "examples": [
                            { "description": "Search entries", "input": { "url": "https://example.com/feed.xml", "query": "rust", "limit": 5 } }
                        ],
                        "_meta": {
                            "category": "search",
                            "tags": ["feeds", "rss"],
                            "auth_required": false,
                            "supports_output_format": true,
                            "supports_cursor": true
                        }
                    })
                    .as_object()
                    .expect("Schema object")
                    .clone(),
                ),
                output_schema: None,
                annotations: None,
                icons: None,
            },
            Tool {
                name: Cow::Borrowed("discover_feeds"),
                title: None,
                description: Some(Cow::Borrowed(
                    "Discover RSS/Atom feeds linked from a webpage. Use when you have a site \
URL, not a feed URL. Example: url=\"https://blog.rust-lang.org\".",
                )),
                input_schema: Arc::new(
                    json!({
                        "type": "object",
                        "properties": {
                            "url": {
                                "type": "string",
                                "description": "URL of the webpage to inspect"
                            }
                        },
                        "required": ["url"]
                    })
                    .as_object()
                    .expect("Schema object")
                    .clone(),
                ),
                output_schema: None,
                annotations: None,
                icons: None,
            },
            Tool {
                name: Cow::Borrowed("describe"),
                title: None,
                description: Some(Cow::Borrowed(
                    "What this connector gives an index: the entry kind, its identity rule, the feed listing, the changes a feed can show (never a removal) and the list and get tools. Takes no arguments. Returns rzn.describe/v2.",
                )),
                input_schema: Arc::new(
                    json!({"type": "object", "properties": {}, "_meta": {"category": "describe", "supports_output_format": false}})
                        .as_object()
                        .expect("Schema object")
                        .clone(),
                ),
                output_schema: None,
                annotations: None,
                icons: None,
            },
            Tool {
                name: Cow::Borrowed("get_entry"),
                title: None,
                description: Some(Cow::Borrowed(
                    "Fetch whole entries by key from a feed's current window, content inline. \
Use after list_entries with the same url and the entry keys. Returns {items, not_modified, gone, failed}; \
an entry no longer in the feed window is a failed key (not_in_feed_window), never gone: a feed cannot show removal. \
Example: url=\"https://example.com/feed.xml\" item_refs=[\"rss:entry:...\"].",
                )),
                input_schema: Arc::new(
                    json!({
                        "type": "object",
                        "properties": {
                            "url": {"type": "string", "description": "URL of the RSS/Atom feed the keys came from"},
                            "item_ref": {"type": "string", "description": "One entry key"},
                            "item_refs": {"type": "array", "items": {"type": "string"}, "description": "Entry keys (at most 50)"}
                        },
                        "required": ["url"],
                        "_meta": {"category": "read", "tags": ["feeds", "rss"], "auth_required": false, "supports_output_format": false, "supports_cursor": false}
                    })
                    .as_object()
                    .expect("Schema object")
                    .clone(),
                ),
                output_schema: None,
                annotations: None,
                icons: None,
            },
        ];

        Ok(ListToolsResult {
            tools,
            next_cursor: None,
        })
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParam,
    ) -> Result<CallToolResult, ConnectorError> {
        match request.name.as_ref() {
            "describe" => crate::utils::structured_result(&description()),
            "get_entry" => {
                let args: GetEntryArgs = serde_json::from_value(
                    serde_json::to_value(request.arguments.unwrap_or_default())
                        .map_err(ConnectorError::SerdeJson)?,
                )
                .map_err(|e| ConnectorError::InvalidParams(e.to_string()))?;
                let mut keys = args.item_refs;
                keys.extend(args.item_ref);
                if keys.is_empty() {
                    return Err(ConnectorError::InvalidParams(
                        "item_ref or item_refs is required".to_string(),
                    ));
                }
                if keys.len() > GET_BATCH_MAX as usize {
                    return Err(ConnectorError::InvalidParams(format!(
                        "at most {GET_BATCH_MAX} keys per call"
                    )));
                }
                let mut batch = ItemsBatch::default();
                match self.fetch_feed(&args.url).await {
                    Ok(feed) => {
                        for key in keys {
                            match feed.entries.iter().find(|e| rss_item_ref(e) == key) {
                                Some(entry) => {
                                    batch.items.push(rss_item_from_entry(entry, &args.url))
                                }
                                None => {
                                    batch.failed.insert(
                                        key,
                                        GetError {
                                            class: GetErrorClass::Permanent,
                                            retry_after_s: None,
                                            code: Some("not_in_feed_window".to_string()),
                                            message: Some("the entry is not in the feed's current window; a feed cannot say it was removed".to_string()),
                                        },
                                    );
                                }
                            }
                        }
                    }
                    Err(failure) => {
                        for key in keys {
                            batch.failed.insert(key, failure.to_error());
                        }
                    }
                }
                crate::utils::structured_result(&batch)
            }
            "get_feed" => {
                let args: GetFeedArgs = serde_json::from_value(
                    serde_json::to_value(request.arguments.unwrap_or_default())
                        .map_err(ConnectorError::SerdeJson)?,
                )
                .map_err(|e| ConnectorError::InvalidParams(e.to_string()))?;

                let item_v2 = args.output_format == OutputFormat::ItemV2;
                let feed = match self.fetch_feed(&args.url).await {
                    Ok(feed) => feed,
                    Err(failure) if item_v2 => {
                        return crate::utils::structured_result(&failed_page(&failure))
                    }
                    Err(failure) => return Err(failure.into_connector_error()),
                };
                let limit = args.limit.unwrap_or(5);

                if args.output_format == OutputFormat::ItemV2 {
                    let items = feed
                        .entries
                        .iter()
                        .take(limit)
                        .map(|e| rss_item_from_entry(e, &args.url))
                        .collect::<Vec<_>>();
                    // A total cap that cut the feed short is partial, not the end.
                    let page = if feed.entries.len() > limit {
                        ItemsPage::stopped(items, Listing::Feed, StopReason::Limit)
                    } else {
                        ItemsPage::new(items, None, Listing::Feed)
                    };
                    return crate::utils::structured_result(&page);
                }

                // Convert feed-rs model to JSON
                // We'll construct a simplified version to avoid huge blobs
                let entries: Vec<Value> = feed
                    .entries
                    .iter()
                    .take(limit)
                    .map(|e| {
                        json!({
                            "id": e.id,
                            "title": e.title.as_ref().map(|t| t.content.clone()),
                            "link": e.links.first().map(|l| l.href.clone()),
                            "published": e.published.map(|d| d.to_rfc3339()),
                            "summary": e.summary.as_ref().map(|s| s.content.clone()),
                        })
                    })
                    .collect();

                let data = json!({
                    "title": feed.title.as_ref().map(|t| t.content.clone()),
                    "description": feed.description.as_ref().map(|d| d.content.clone()),
                    "link": feed.links.first().map(|l| l.href.clone()),
                    "entries_count": feed.entries.len(),
                    "entries": entries // First 5
                });

                Ok(structured_result_with_text(
                    &data,
                    Some(serde_json::to_string(&data)?),
                )?)
            }
            "list_entries" => {
                let args: ListEntriesArgs = serde_json::from_value(
                    serde_json::to_value(request.arguments.unwrap_or_default())
                        .map_err(ConnectorError::SerdeJson)?,
                )
                .map_err(|e| ConnectorError::InvalidParams(e.to_string()))?;

                let item_v2 = args.output_format == OutputFormat::ItemV2;
                let feed = match self.fetch_feed(&args.url).await {
                    Ok(feed) => feed,
                    Err(failure) if item_v2 => {
                        return crate::utils::structured_result(&failed_page(&failure))
                    }
                    Err(failure) => return Err(failure.into_connector_error()),
                };
                // Page size, not a total cap; a zero would repeat one cursor forever.
                let limit = args.limit.unwrap_or(10);

                if item_v2 {
                    let limit = limit.max(1);
                    let cursor_str = args.cursor.as_deref();
                    let cursor = cursor_str.and_then(ingest::decode_cursor::<RssCursor>);
                    if cursor_str.is_some() && cursor.is_none() {
                        return Err(ConnectorError::InvalidParams("Invalid cursor".to_string()));
                    }
                    if let Some(ref c) = cursor {
                        if c.url != args.url || c.query.is_some() {
                            return Err(ConnectorError::InvalidParams(
                                "Cursor does not match feed URL".to_string(),
                            ));
                        }
                    }
                    let offset = cursor.map(|c| c.offset).unwrap_or(0);
                    let entries: Vec<&feed_rs::model::Entry> = feed.entries.iter().collect();
                    let page = window_page(&entries, &args.url, None, offset, limit)?;
                    return crate::utils::structured_result(&page);
                }

                let entries: Vec<Value> = feed.entries.iter().take(limit).map(|e| {
                    json!({
                        "id": e.id,
                        "title": e.title.as_ref().map(|t| t.content.clone()),
                        "link": e.links.first().map(|l| l.href.clone()),
                        "published": e.published.map(|d| d.to_rfc3339()),
                        "updated": e.updated.map(|d| d.to_rfc3339()),
                        "summary": e.summary.as_ref().map(|s| s.content.clone()),
                        "content": e.content.as_ref().map(|c| c.body.clone().unwrap_or_default()),
                        "authors": e.authors.iter().map(|a| a.name.clone()).collect::<Vec<_>>()
                    })
                }).collect();

                let data = json!({
                    "url": args.url,
                    "count": entries.len(),
                    "entries": entries
                });

                Ok(structured_result_with_text(
                    &data,
                    Some(serde_json::to_string(&data)?),
                )?)
            }
            "search_feed" => {
                let args: SearchFeedArgs = serde_json::from_value(
                    serde_json::to_value(request.arguments.unwrap_or_default())
                        .map_err(ConnectorError::SerdeJson)?,
                )
                .map_err(|e| ConnectorError::InvalidParams(e.to_string()))?;

                let item_v2 = args.output_format == OutputFormat::ItemV2;
                let feed = match self.fetch_feed(&args.url).await {
                    Ok(feed) => feed,
                    Err(failure) if item_v2 => {
                        return crate::utils::structured_result(&failed_page(&failure))
                    }
                    Err(failure) => return Err(failure.into_connector_error()),
                };
                let limit = args.limit.unwrap_or(10);
                let query_lower = args.query.to_lowercase();

                let matching_entries: Vec<_> = feed
                    .entries
                    .iter()
                    .filter(|e| {
                        let title_match = e
                            .title
                            .as_ref()
                            .is_some_and(|t| t.content.to_lowercase().contains(&query_lower));
                        let summary_match = e
                            .summary
                            .as_ref()
                            .is_some_and(|s| s.content.to_lowercase().contains(&query_lower));
                        title_match || summary_match
                    })
                    .collect();

                if item_v2 {
                    let limit = limit.max(1);
                    let cursor_str = args.cursor.as_deref();
                    let cursor = cursor_str.and_then(ingest::decode_cursor::<RssCursor>);
                    if cursor_str.is_some() && cursor.is_none() {
                        return Err(ConnectorError::InvalidParams("Invalid cursor".to_string()));
                    }
                    if let Some(ref c) = cursor {
                        if c.url != args.url || c.query.as_deref() != Some(args.query.as_str()) {
                            return Err(ConnectorError::InvalidParams(
                                "Cursor does not match feed URL/query".to_string(),
                            ));
                        }
                    }
                    let offset = cursor.map(|c| c.offset).unwrap_or(0);
                    let page = window_page(
                        &matching_entries,
                        &args.url,
                        Some(args.query.as_str()),
                        offset,
                        limit,
                    )?;
                    return crate::utils::structured_result(&page);
                }

                let entries: Vec<Value> = matching_entries
                    .iter()
                    .take(limit)
                    .map(|e| {
                        json!({
                            "id": e.id,
                            "title": e.title.as_ref().map(|t| t.content.clone()),
                            "link": e.links.first().map(|l| l.href.clone()),
                            "published": e.published.map(|d| d.to_rfc3339()),
                            "updated": e.updated.map(|d| d.to_rfc3339()),
                            "summary": e.summary.as_ref().map(|s| s.content.clone()),
                            "content": e.content.as_ref().map(|c| c.body.clone().unwrap_or_default()),
                            "authors": e.authors.iter().map(|a| a.name.clone()).collect::<Vec<_>>()
                        })
                    })
                    .collect();

                let data = json!({
                    "url": args.url,
                    "query": args.query,
                    "count": entries.len(),
                    "results": entries
                });

                Ok(structured_result_with_text(
                    &data,
                    Some(serde_json::to_string(&data)?),
                )?)
            }
            "discover_feeds" => {
                let args: DiscoverFeedsArgs = serde_json::from_value(
                    serde_json::to_value(request.arguments.unwrap_or_default())
                        .map_err(ConnectorError::SerdeJson)?,
                )
                .map_err(|e| ConnectorError::InvalidParams(e.to_string()))?;

                let response = self
                    .client
                    .get(&args.url)
                    .send()
                    .await
                    .map_err(ConnectorError::HttpRequest)?;

                if !response.status().is_success() {
                    return Err(ConnectorError::Other(format!(
                        "Failed to fetch webpage: {}",
                        response.status()
                    )));
                }

                let html_content = response.text().await.map_err(ConnectorError::HttpRequest)?;
                let document = Html::parse_document(&html_content);

                let selector = Selector::parse("link[rel='alternate'][type*='rss'], link[rel='alternate'][type*='atom'], link[rel='alternate'][type*='json']").unwrap();

                let mut feeds = Vec::new();
                for element in document.select(&selector) {
                    if let Some(href) = element.value().attr("href") {
                        feeds.push(json!({
                            "url": href,
                            "title": element.value().attr("title"),
                            "type": element.value().attr("type"),
                        }));
                    }
                }

                let data = json!({
                    "searched_url": args.url,
                    "found_feeds": feeds,
                });

                Ok(structured_result_with_text(
                    &data,
                    Some(serde_json::to_string(&data)?),
                )?)
            }
            _ => Err(ConnectorError::ToolNotFound),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::item::{items_page_from_value, ITEMS_V2_TYPE};
    use std::collections::{BTreeSet, HashMap};
    use std::io::{Read, Write};

    const WINDOW1: &str = include_str!("../../../tests/fixtures/rss/window1.xml");
    const WINDOW2: &str = include_str!("../../../tests/fixtures/rss/window2.xml");
    const ATOM: &str = include_str!("../../../tests/fixtures/rss/atom.xml");

    #[test]
    fn podcast_enclosure_requires_audio_without_inline_transcript() {
        let audio = r#"<enclosure url="https://example.org/play" type="audio/mpeg"/>"#;
        for (extra, missing) in [
            (audio.to_owned(), true),
            (
                format!(r#"{audio}<podcast:transcript url="https://example.org/file.vtt"/>"#),
                true,
            ),
            (
                r#"<enclosure url="https://example.org/show.MP3?q=1"/>"#.into(),
                true,
            ),
            (
                r#"<enclosure url="https://example.org/show.mp3" type="image/jpeg"/>"#.into(),
                false,
            ),
            (
                r#"<enclosure url="https://example.org/show.mp4" type="video/mp4"/>"#.into(),
                false,
            ),
            (String::new(), false),
            (
                format!("{audio}<media:text>Spoken words</media:text>"),
                false,
            ),
        ] {
            let xml = format!(
                r#"<rss version="2.0" xmlns:media="http://search.yahoo.com/mrss/"
                xmlns:podcast="https://podcastindex.org/namespace/1.0"><channel>
                <title>Show</title><link>https://example.org</link><description>Feed</description>
                <item><guid>episode</guid><title>Title</title><description>Notes</description>
                {extra}</item></channel></rss>"#
            );
            let feed = parse_feed(xml.as_bytes()).unwrap();
            let item = rss_item_from_entry(&feed.entries[0], "https://example.org/feed");
            item.check().unwrap();
            assert!(item.truncated.is_none());
            assert_eq!(
                item.fields.get("captions").cloned(),
                missing.then(|| json!("description_only")),
                "{extra}"
            );
            assert_eq!(
                item.document.unwrap().content_base64.as_deref(),
                Some("Tm90ZXM=")
            );
        }
    }

    /// A local feed host: path -> (status, extra header, body). Each request gets the answer
    /// for its path; a path with several answers hands them out in order, then repeats the last.
    fn serve(
        routes: Vec<(&'static str, Vec<(u16, Option<&'static str>, &'static str)>)>,
    ) -> String {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let mut table: HashMap<&'static str, Vec<(u16, Option<&'static str>, &'static str)>> =
            routes.into_iter().collect();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { break };
                let mut buf = [0u8; 4096];
                let n = stream.read(&mut buf).unwrap_or(0);
                let request = String::from_utf8_lossy(&buf[..n]);
                let path = request.split_whitespace().nth(1).unwrap_or("/").to_string();
                let answers = table.get_mut(path.as_str());
                let (status, header, body) = match answers {
                    Some(list) if list.len() > 1 => list.remove(0),
                    Some(list) => list[0],
                    None => (404, None, ""),
                };
                let response = format!(
                    "HTTP/1.1 {status} X\r\nContent-Type: application/xml\r\n{}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    header.map(|h| format!("{h}\r\n")).unwrap_or_default(),
                    body.len()
                );
                let _ = stream.write_all(response.as_bytes());
            }
        });
        base
    }

    async fn connector() -> RssConnector {
        RssConnector::new(AuthDetails::new()).await.unwrap()
    }

    async fn call(c: &RssConnector, name: &str, args: Value) -> Value {
        let result = c
            .call_tool(CallToolRequestParam {
                name: name.to_string().into(),
                arguments: args.as_object().cloned(),
            })
            .await
            .unwrap();
        result.structured_content.expect("structured content")
    }

    fn keys(page: &ItemsPage) -> Vec<String> {
        page.items.iter().map(|i| i.key.clone()).collect()
    }

    async fn list(c: &RssConnector, url: &str, extra: Value) -> ItemsPage {
        let mut args = json!({"url": url, "output_format": "item_v2"});
        args.as_object_mut()
            .unwrap()
            .extend(extra.as_object().cloned().unwrap_or_default());
        let value = call(c, "list_entries", args).await;
        items_page_from_value(value).expect("a valid page")
    }

    /// A1: describe advertises a feed listing, and the tools it names exist and work in
    /// item_v2 mode, so the binding cannot drift.
    #[tokio::test]
    async fn a1_describe_advertises_feed_and_names_working_tools() {
        let base = serve(vec![("/w1", vec![(200, None, WINDOW1)])]);
        let c = connector().await;
        let description = call(&c, "describe", json!({})).await;
        assert_eq!(description["type"], "rzn.describe/v2");
        assert_eq!(description["connector"], "rss");
        let kind = &description["kinds"][0];
        assert_eq!(kind["kind"], "entry");
        assert_eq!(kind["listing"], "feed");
        let tools: BTreeSet<String> = c
            .list_tools(None)
            .await
            .unwrap()
            .tools
            .iter()
            .map(|t| t.name.to_string())
            .collect();
        let list_tool = kind["list_tool"].as_str().unwrap();
        let get_tool = kind["get_tool"].as_str().unwrap();
        assert!(tools.contains(list_tool) && tools.contains(get_tool));
        assert!(kind["get_batch_max"].as_u64().unwrap() >= 2);

        let url = format!("{base}/w1");
        let page = items_page_from_value(
            call(
                &c,
                list_tool,
                json!({"url": url, "output_format": "item_v2"}),
            )
            .await,
        )
        .unwrap();
        assert_eq!(page.listing, Listing::Feed);
        assert_eq!(page.stop_reason, StopReason::Exhausted);
        // The listing supplies whole items and get returns the same item for the key.
        let refs: Vec<String> = keys(&page);
        let batch = crate::item::get_answer_from_value(
            call(&c, get_tool, json!({"url": url, "item_refs": refs})).await,
        )
        .unwrap();
        assert_eq!(batch.items, page.items);
        assert!(batch.gone.is_empty() && batch.failed.is_empty());
        for item in &page.items {
            item.check().expect("a listed entry is a whole item");
        }
    }

    /// A2: the same GUID in two overlapping windows (reordered, with new entries on top) is the
    /// same key; an entry with no GUID keys from its link; keys carry no position.
    #[tokio::test]
    async fn a2_repeated_guid_resolves_to_same_key() {
        let base = serve(vec![
            ("/w1", vec![(200, None, WINDOW1)]),
            ("/w2", vec![(200, None, WINDOW2)]),
        ]);
        let c = connector().await;
        let one = list(&c, &format!("{base}/w1"), json!({})).await;
        let two = list(&c, &format!("{base}/w2"), json!({})).await;
        let by_title = |page: &ItemsPage, title: &str| {
            page.items
                .iter()
                .find(|i| i.title.as_deref() == Some(title))
                .unwrap_or_else(|| panic!("{title}"))
                .key
                .clone()
        };
        for title in ["Second post", "Third post"] {
            assert_eq!(by_title(&one, title), by_title(&two, title));
        }
        assert_eq!(
            by_title(&one, "Second post"),
            format!("rss:entry:{}", b64("tag:blog.example,2026:second"))
        );
        // No GUID: the link; neither: a hash of stable content.
        assert_eq!(
            by_title(&one, "First post, no guid"),
            format!("rss:link:{}", b64("https://blog.example/first"))
        );
        assert!(by_title(&one, "Zeroth post, no guid and no link").starts_with("rss:hash:"));
        // The same page read twice gives the same keys; keys are distinct within a window.
        let again = list(&c, &format!("{base}/w1"), json!({})).await;
        assert_eq!(keys(&one), keys(&again));
        assert_eq!(
            keys(&one).iter().collect::<BTreeSet<_>>().len(),
            keys(&one).len()
        );
        // The same GUID at another feed position is still the same key.
        let reordered = list(&c, &format!("{base}/w2"), json!({"limit": 1})).await;
        assert_ne!(reordered.items[0].key, keys(&one)[0]);
    }

    /// A3: no `updated` means no marker; published_at only from a real published date; nothing
    /// from the clock.
    #[tokio::test]
    async fn a3_absent_updated_stays_unknown() {
        let base = serve(vec![
            ("/w1", vec![(200, None, WINDOW1)]),
            ("/atom", vec![(200, None, ATOM)]),
        ]);
        let c = connector().await;
        let page = list(&c, &format!("{base}/w1"), json!({})).await;
        let second = page
            .items
            .iter()
            .find(|i| i.title.as_deref() == Some("Second post"))
            .unwrap();
        assert_eq!(second.marker, None);
        // The channel's lastBuildDate is not any entry's update time.
        assert!(page.items.iter().all(|i| i.marker.is_none()));
        assert_eq!(
            second.published_at.as_deref(),
            Some("2026-12-14T09:00:00+00:00")
        );
        // Atom: updated without published must not become published_at.
        let atom = list(&c, &format!("{base}/atom"), json!({})).await;
        let only_updated = atom
            .items
            .iter()
            .find(|i| i.title.as_deref() == Some("Updated only, no published"))
            .unwrap();
        assert_eq!(only_updated.published_at, None);
        assert_eq!(
            only_updated.marker.as_deref(),
            Some("2026-12-11T08:00:00+00:00")
        );
        // An entry with both keeps both, each from its own field.
        let both = atom
            .items
            .iter()
            .find(|i| i.title.as_deref() == Some("With updated"))
            .unwrap();
        assert_eq!(
            both.published_at.as_deref(),
            Some("2026-12-10T08:00:00+00:00")
        );
        assert_eq!(both.marker.as_deref(), Some("2026-12-17T08:00:00+00:00"));
        // No entry carries a date from the clock.
        let year = chrono::Utc::now().format("%Y-%m-%d").to_string();
        for item in page.items.iter().chain(atom.items.iter()) {
            assert!(!item
                .published_at
                .clone()
                .unwrap_or_default()
                .starts_with(&year));
            assert!(!item.marker.clone().unwrap_or_default().starts_with(&year));
        }
    }

    /// A4: two recorded windows of one feed; the older entries rolled off. Window 2 yields
    /// nothing for them: no removed key, no gone, no tombstone, and describe cannot say deleted.
    #[tokio::test]
    async fn a4_feed_expiry_never_emits_a_tombstone() {
        let base = serve(vec![
            ("/w1", vec![(200, None, WINDOW1)]),
            ("/w2", vec![(200, None, WINDOW2)]),
        ]);
        let c = connector().await;
        let description = call(&c, "describe", json!({})).await;
        let changes = description["kinds"][0]["change_types"].as_array().unwrap();
        assert!(!changes.iter().any(|c| c == "deleted"));

        let one = list(&c, &format!("{base}/w1"), json!({})).await;
        let rolled: Vec<String> = one
            .items
            .iter()
            .filter(|i| {
                matches!(
                    i.title.as_deref(),
                    Some("First post, no guid") | Some("Zeroth post, no guid and no link")
                )
            })
            .map(|i| i.key.clone())
            .collect();
        assert_eq!(rolled.len(), 2);

        let value = call(
            &c,
            "list_entries",
            json!({"url": format!("{base}/w2"), "output_format": "item_v2"}),
        )
        .await;
        assert_eq!(value["stop_reason"], "exhausted");
        assert_eq!(value["listing"], "feed");
        assert!(value.get("removed").is_none() && value.get("mode").is_none());
        assert!(value.get("state").is_none());
        let two = items_page_from_value(value).unwrap();
        assert!(two.removed.is_empty());
        assert!(rolled.iter().all(|k| !keys(&two).contains(k)));
        assert_eq!(two.items.len(), 4);

        // Asking for a rolled-off key is a failed key, never gone.
        let answer = call(
            &c,
            "get_entry",
            json!({"url": format!("{base}/w2"), "item_refs": rolled}),
        )
        .await;
        assert_eq!(answer["gone"], json!([]));
        assert_eq!(answer["items"], json!([]));
        for key in &rolled {
            assert_eq!(answer["failed"][key]["code"], "not_in_feed_window");
        }
    }

    /// Page rules: small pages continue with a position-only cursor, the walk ends exhausted
    /// with the same keys as one big page, a total cap is `limit`, and limit 0 cannot loop.
    #[tokio::test]
    async fn pages_follow_the_rules_and_cursors_are_positions() {
        let base = serve(vec![("/w1", vec![(200, None, WINDOW1)])]);
        let c = connector().await;
        let url = format!("{base}/w1");
        let whole = list(&c, &url, json!({})).await;

        let mut walked = Vec::new();
        let mut cursor: Option<String> = None;
        let mut pages = 0;
        loop {
            let extra = match &cursor {
                Some(c) => json!({"limit": 1, "cursor": c}),
                None => json!({"limit": 1}),
            };
            let page = list(&c, &url, extra).await;
            pages += 1;
            assert!(pages <= 10, "cursor loop");
            walked.extend(keys(&page));
            match page.stop_reason {
                StopReason::Continue => {
                    let next = page.next_cursor.clone().unwrap();
                    // Position-like and small: no ids in it.
                    let decoded: RssCursor = ingest::decode_cursor(&next).unwrap();
                    assert_eq!(decoded.offset, pages);
                    assert!(next.len() < 200);
                    cursor = Some(next);
                }
                StopReason::Exhausted => {
                    assert!(page.next_cursor.is_none());
                    break;
                }
                other => panic!("unexpected {other:?}"),
            }
        }
        assert_eq!(walked, keys(&whole));
        assert_eq!(pages, 4);

        // limit 0 still makes progress and terminates.
        let zero = list(&c, &url, json!({"limit": 0})).await;
        assert_eq!(zero.items.len(), 1);

        // get_feed: a total cap that cut the feed short is limit, an uncut feed is exhausted.
        let capped = items_page_from_value(
            call(
                &c,
                "get_feed",
                json!({"url": url, "limit": 2, "output_format": "item_v2"}),
            )
            .await,
        )
        .unwrap();
        assert_eq!(capped.stop_reason, StopReason::Limit);
        assert!(capped.next_cursor.is_none());
        let all = items_page_from_value(
            call(
                &c,
                "get_feed",
                json!({"url": url, "limit": 10, "output_format": "item_v2"}),
            )
            .await,
        )
        .unwrap();
        assert_eq!(all.stop_reason, StopReason::Exhausted);
        assert_eq!(ITEMS_V2_TYPE, all.type_field);
    }

    /// A failed list in item_v2 mode is a typed error page; raw mode keeps its tool error.
    #[tokio::test]
    async fn failures_are_typed_pages() {
        let base = serve(vec![
            ("/429", vec![(429, Some("Retry-After: 7"), "")]),
            ("/503", vec![(503, None, "")]),
            ("/404", vec![(404, None, "")]),
            ("/bad", vec![(200, None, "not a feed")]),
        ]);
        let c = connector().await;
        let cases = [
            ("/429", GetErrorClass::RateLimited, Some(7)),
            ("/503", GetErrorClass::Transient, None),
            ("/404", GetErrorClass::Permanent, None),
            ("/bad", GetErrorClass::Permanent, None),
        ];
        for (path, class, retry) in cases {
            let page = list(&c, &format!("{base}{path}"), json!({})).await;
            assert_eq!(page.stop_reason, StopReason::Error, "{path}");
            assert!(page.items.is_empty() && page.next_cursor.is_none());
            let error = page.error.unwrap();
            assert_eq!(error.class, class, "{path}");
            assert_eq!(error.retry_after_s, retry, "{path}");
        }
        let raw = c
            .call_tool(CallToolRequestParam {
                name: "list_entries".into(),
                arguments: json!({"url": format!("{base}/404")}).as_object().cloned(),
            })
            .await;
        assert!(raw.is_err());
    }

    #[test]
    fn status_classes() {
        assert_eq!(
            classify_status(429, Some(3)),
            (GetErrorClass::RateLimited, Some(3))
        );
        assert_eq!(classify_status(500, None).0, GetErrorClass::Transient);
        assert_eq!(classify_status(408, None).0, GetErrorClass::Transient);
        assert_eq!(
            classify_status(403, Some(3)),
            (GetErrorClass::Permanent, None)
        );
    }
}
