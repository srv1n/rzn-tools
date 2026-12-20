use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use crate::auth::AuthDetails;
use crate::error::ConnectorError;
use crate::http::{Egress, HttpClient};
use crate::ingest::{self, OutputFormat};
use crate::item::{GetError, GetErrorClass, ItemsPage, Listing, StopReason};
use crate::utils::{html_to_text, structured_result, structured_result_with_text};
use crate::Connector;
use crate::{URLParamExtraction, URLPatternSpec};
use rmcp::model::*;
use urlencoding;

// Import the types module
mod item_v2;
mod types;
pub use types::{AlgoliaHit, HackerNewsItem, ItemType, SimpleItem};

const DEFAULT_STORY_FIELDS: &[&str] = &["title", "text"];
const DEFAULT_COMMENT_FIELDS: &[&str] = &["text"];

const STORY_FIELD_ORDER: &[&str] = &[
    "id",
    "title",
    "text",
    "url",
    "author",
    "created_at",
    "created_at_i",
    "type",
    "points",
    "parent_id",
    "story_id",
    "options",
];

const COMMENT_FIELD_ORDER: &[&str] = &[
    "id",
    "text",
    "author",
    "created_at",
    "created_at_i",
    "parent_id",
    "story_id",
    "points",
];

fn parse_field_sets(args: &serde_json::Map<String, Value>) -> (HashSet<String>, HashSet<String>) {
    (
        parse_field_list(args.get("storyFields"), DEFAULT_STORY_FIELDS),
        parse_field_list(args.get("commentFields"), DEFAULT_COMMENT_FIELDS),
    )
}

fn parse_field_list(value: Option<&Value>, defaults: &[&str]) -> HashSet<String> {
    let mut fields: HashSet<String> = defaults.iter().map(|s| s.to_string()).collect();

    if let Some(raw) = value {
        match raw {
            Value::Array(items) => {
                for item in items {
                    if let Some(text) = item.as_str() {
                        update_field_set(&mut fields, text);
                    }
                }
            }
            Value::String(text) => {
                for part in text.split(',') {
                    let trimmed = part.trim();
                    if !trimmed.is_empty() {
                        update_field_set(&mut fields, trimmed);
                    }
                }
            }
            _ => {}
        }
    }

    if fields.is_empty() {
        for default in defaults {
            fields.insert((*default).to_string());
        }
    }

    fields
}

fn update_field_set(fields: &mut HashSet<String>, raw: &str) {
    if raw.is_empty() {
        return;
    }

    let normalized = raw.trim();
    if normalized.starts_with('-') || normalized.starts_with('!') {
        let key = normalized
            .trim_start_matches('-')
            .trim_start_matches('!')
            .trim();
        if !key.is_empty() {
            fields.remove(key);
        }
    } else {
        fields.insert(normalized.to_string());
    }
}

#[derive(Debug, Serialize, Deserialize, Clone)]
struct HnPageCursor {
    page: i64,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
struct HnStoriesCursor {
    offset: usize,
    limit: usize,
    story_type: String,
}

fn parse_output_format(
    args: &serde_json::Map<String, Value>,
) -> Result<OutputFormat, ConnectorError> {
    ingest::output_format_from_args(args)
}

fn extract_hn_id_from_url(url: &str) -> Option<i64> {
    let marker = "item?id=";
    let idx = url.find(marker)?;
    let rest = &url[idx + marker.len()..];
    let id_str = rest.split('&').next()?.trim();
    id_str.parse::<i64>().ok()
}

fn parse_i64_arg(value: &Value) -> Option<i64> {
    value
        .as_i64()
        .or_else(|| value.as_u64().and_then(|num| i64::try_from(num).ok()))
        .or_else(|| {
            value
                .as_str()
                .and_then(|text| text.trim().parse::<i64>().ok())
        })
}

fn parse_usize_arg(value: &Value) -> Option<usize> {
    value
        .as_u64()
        .and_then(|num| usize::try_from(num).ok())
        .or_else(|| {
            value
                .as_i64()
                .filter(|num| *num >= 0)
                .and_then(|num| usize::try_from(num).ok())
        })
        .or_else(|| {
            value
                .as_str()
                .and_then(|text| text.trim().parse::<usize>().ok())
        })
}

fn resolve_hn_id(args: &serde_json::Map<String, Value>) -> Result<i64, ConnectorError> {
    for key in ["id"] {
        if let Some(id) = args.get(key).and_then(parse_i64_arg) {
            return Ok(id);
        }
    }
    if let Some(item_ref) = args.get("item_ref").and_then(|v| v.as_str()) {
        if let Some((_kind, id)) = ingest::parse_item_ref_for_connector(item_ref, "hackernews") {
            if let Ok(id_num) = id.parse::<i64>() {
                return Ok(id_num);
            }
        }
    }
    if let Some(url) = args.get("url").and_then(|v| v.as_str()) {
        if let Some(id) = extract_hn_id_from_url(url) {
            return Ok(id);
        }
    }
    Err(ConnectorError::InvalidParams(
        "Missing 'id'. Provide id, item_ref, or url.".to_string(),
    ))
}

fn parse_bounded_usize(
    args: &serde_json::Map<String, Value>,
    key: &str,
    default: usize,
    min: usize,
    max: usize,
) -> usize {
    args.get(key)
        .and_then(parse_usize_arg)
        .unwrap_or(default)
        .clamp(min, max)
}

fn parse_hn_response_format(args: &serde_json::Map<String, Value>, default: &str) -> String {
    args.get("response_format")
        .and_then(|v| v.as_str())
        .unwrap_or(default)
        .to_string()
}

fn plain_text(text: Option<&str>) -> String {
    html_to_text(text.unwrap_or("")).trim().to_string()
}

fn count_hn_comments(item: &HackerNewsItem) -> usize {
    item.children
        .as_ref()
        .map(|children| {
            children
                .iter()
                .filter(|child| matches!(child.r#type, Some(ItemType::Comment)))
                .map(|child| 1 + count_hn_comments(child))
                .sum()
        })
        .unwrap_or(0)
}

fn compact_hit_payload(hit: &AlgoliaHit) -> Option<Value> {
    let id = hit.object_id.as_ref()?.parse::<i64>().ok()?;
    let title = hit
        .title
        .clone()
        .or(hit.story_title.clone())
        .unwrap_or_default();
    let text = plain_text(hit.comment_text.as_deref().or(hit.story_text.as_deref()));
    let mut map = serde_json::Map::new();

    map.insert(
        "kind".to_string(),
        json!(if hit.is_story() { "thread" } else { "comment" }),
    );
    map.insert("id".to_string(), json!(id));
    if !title.is_empty() {
        map.insert("title".to_string(), json!(title));
    }
    if !text.is_empty() {
        map.insert("text".to_string(), json!(text));
    }
    if let Some(url) = &hit.url {
        map.insert("url".to_string(), json!(url));
    }
    map.insert(
        "hn_url".to_string(),
        json!(format!("https://news.ycombinator.com/item?id={id}")),
    );
    if let Some(author) = &hit.author {
        map.insert("author".to_string(), json!(author));
    }
    if let Some(created_at) = hn_created_at_hit(hit) {
        map.insert("created_at".to_string(), json!(created_at));
    }
    if let Some(points) = hit.points {
        map.insert("points".to_string(), json!(points));
    }
    if let Some(story_id) = hit.story_id {
        map.insert("story_id".to_string(), json!(story_id));
    }
    if let Some(parent_id) = hit.parent_id {
        map.insert("parent_id".to_string(), json!(parent_id));
    }
    if let Some(children) = &hit.children {
        map.insert("comment_count".to_string(), json!(children.len()));
    }

    Some(Value::Object(map))
}

fn compact_story_payload(item: &HackerNewsItem) -> Value {
    let id = item.id.unwrap_or_default();
    let mut map = serde_json::Map::new();

    map.insert("id".to_string(), json!(id));
    map.insert(
        "title".to_string(),
        json!(item.title.clone().unwrap_or_default()),
    );
    let text = plain_text(item.text.as_deref());
    if !text.is_empty() {
        map.insert("text".to_string(), json!(text));
    }
    if let Some(url) = &item.url {
        map.insert("url".to_string(), json!(url));
    }
    if id > 0 {
        map.insert(
            "hn_url".to_string(),
            json!(format!("https://news.ycombinator.com/item?id={id}")),
        );
    }
    if let Some(author) = &item.author {
        map.insert("author".to_string(), json!(author));
    }
    if let Some(created_at) = hn_created_at_item(item) {
        map.insert("created_at".to_string(), json!(created_at));
    }
    if let Some(points) = item.points {
        map.insert("points".to_string(), json!(points));
    }
    map.insert("comment_count".to_string(), json!(count_hn_comments(item)));

    Value::Object(map)
}

fn append_compact_comments(
    item: &HackerNewsItem,
    depth: usize,
    remaining: &mut usize,
    out: &mut Vec<Value>,
) {
    if *remaining == 0 {
        return;
    }

    let Some(children) = item.children.as_ref() else {
        return;
    };

    for child in children {
        if *remaining == 0 {
            return;
        }
        if !matches!(child.r#type, Some(ItemType::Comment)) {
            continue;
        }

        let mut map = serde_json::Map::new();
        if let Some(id) = child.id {
            map.insert("id".to_string(), json!(id));
        }
        if let Some(parent_id) = child.parent_id {
            map.insert("parent_id".to_string(), json!(parent_id));
        }
        if let Some(author) = &child.author {
            map.insert("author".to_string(), json!(author));
        }
        if let Some(created_at) = hn_created_at_item(child) {
            map.insert("created_at".to_string(), json!(created_at));
        }
        if let Some(points) = child.points {
            map.insert("points".to_string(), json!(points));
        }
        map.insert("depth".to_string(), json!(depth));
        map.insert("text".to_string(), json!(plain_text(child.text.as_deref())));
        out.push(Value::Object(map));
        *remaining = remaining.saturating_sub(1);

        append_compact_comments(child, depth.saturating_add(1), remaining, out);
    }
}

fn compact_thread_payload(item: &HackerNewsItem, max_comments: usize) -> Value {
    let total_comments = count_hn_comments(item);
    let mut remaining = max_comments;
    let mut comments = Vec::new();
    append_compact_comments(item, 0, &mut remaining, &mut comments);

    let id = item.id.unwrap_or_default();
    let mut map = serde_json::Map::new();
    map.insert("id".to_string(), json!(id));
    map.insert(
        "title".to_string(),
        json!(item.title.clone().unwrap_or_default()),
    );
    let text = plain_text(item.text.as_deref());
    if !text.is_empty() {
        map.insert("text".to_string(), json!(text));
    }
    if let Some(url) = &item.url {
        map.insert("url".to_string(), json!(url));
    }
    if id > 0 {
        map.insert(
            "hn_url".to_string(),
            json!(format!("https://news.ycombinator.com/item?id={id}")),
        );
    }
    if let Some(author) = &item.author {
        map.insert("author".to_string(), json!(author));
    }
    if let Some(created_at) = hn_created_at_item(item) {
        map.insert("created_at".to_string(), json!(created_at));
    }
    if let Some(points) = item.points {
        map.insert("points".to_string(), json!(points));
    }
    map.insert("total_comments".to_string(), json!(total_comments));
    map.insert("returned_comments".to_string(), json!(comments.len()));
    map.insert(
        "truncated".to_string(),
        json!(comments.len() < total_comments),
    );
    map.insert("comments".to_string(), Value::Array(comments));

    Value::Object(map)
}

fn hn_created_at_from_timestamp(ts: i64) -> Option<String> {
    if ts <= 0 {
        return None;
    }
    chrono::DateTime::from_timestamp(ts, 0).map(|dt| dt.to_rfc3339())
}

fn hn_created_at_item(item: &HackerNewsItem) -> Option<String> {
    if let Some(created_at) = item.created_at.as_ref() {
        if !created_at.is_empty() {
            return Some(created_at.clone());
        }
    }
    item.created_at_i.and_then(hn_created_at_from_timestamp)
}

fn hn_created_at_hit(hit: &AlgoliaHit) -> Option<String> {
    if let Some(created_at) = hit.created_at.as_ref() {
        if !created_at.is_empty() {
            return Some(created_at.clone());
        }
    }
    hit.created_at_i.and_then(hn_created_at_from_timestamp)
}

fn story_item_to_payload(
    item: &HackerNewsItem,
    story_fields: &HashSet<String>,
    comment_fields: &HashSet<String>,
) -> Value {
    let mut map = serde_json::Map::new();

    for field in STORY_FIELD_ORDER {
        if !story_fields.contains(*field) {
            continue;
        }

        match *field {
            "id" => {
                if let Some(id) = item.id {
                    map.insert("id".to_string(), json!(id));
                }
            }
            "title" => {
                let title = item.title.clone().unwrap_or_default();
                map.insert("title".to_string(), Value::String(title));
            }
            "text" => {
                let text = item.text.clone().unwrap_or_default();
                map.insert("text".to_string(), Value::String(text));
            }
            "url" => {
                if let Some(url) = &item.url {
                    map.insert("url".to_string(), json!(url));
                }
            }
            "author" => {
                if let Some(author) = &item.author {
                    map.insert("author".to_string(), json!(author));
                }
            }
            "created_at" => {
                if let Some(created_at) = &item.created_at {
                    map.insert("created_at".to_string(), json!(created_at));
                }
            }
            "created_at_i" => {
                if let Some(created_at_i) = item.created_at_i {
                    map.insert("created_at_i".to_string(), json!(created_at_i));
                }
            }
            "type" => {
                if let Some(item_type) = &item.r#type {
                    map.insert("type".to_string(), json!(item_type));
                }
            }
            "points" => {
                if let Some(points) = item.points {
                    map.insert("points".to_string(), json!(points));
                }
            }
            "parent_id" => {
                if let Some(parent_id) = item.parent_id {
                    map.insert("parent_id".to_string(), json!(parent_id));
                }
            }
            "story_id" => {
                if let Some(story_id) = item.story_id {
                    map.insert("story_id".to_string(), json!(story_id));
                }
            }
            "options" => {
                if let Some(options) = &item.options {
                    map.insert("options".to_string(), json!(options));
                }
            }
            _ => {}
        }
    }

    let comments = item
        .children
        .as_ref()
        .map(|children| {
            children
                .iter()
                .filter(|child| matches!(child.r#type, Some(ItemType::Comment)))
                .map(|child| comment_item_to_payload(child, comment_fields, true))
                .collect::<Vec<Value>>()
        })
        .unwrap_or_default();

    map.insert("comments".to_string(), Value::Array(comments));

    Value::Object(map)
}

fn comment_item_to_payload(
    item: &HackerNewsItem,
    comment_fields: &HashSet<String>,
    include_children: bool,
) -> Value {
    let mut map = serde_json::Map::new();

    for field in COMMENT_FIELD_ORDER {
        if !comment_fields.contains(*field) {
            continue;
        }

        match *field {
            "id" => {
                if let Some(id) = item.id {
                    map.insert("id".to_string(), json!(id));
                }
            }
            "text" => {
                let text = item.text.clone().unwrap_or_default();
                map.insert("text".to_string(), Value::String(text));
            }
            "author" => {
                if let Some(author) = &item.author {
                    map.insert("author".to_string(), json!(author));
                }
            }
            "created_at" => {
                if let Some(created_at) = &item.created_at {
                    map.insert("created_at".to_string(), json!(created_at));
                }
            }
            "created_at_i" => {
                if let Some(created_at_i) = item.created_at_i {
                    map.insert("created_at_i".to_string(), json!(created_at_i));
                }
            }
            "parent_id" => {
                if let Some(parent_id) = item.parent_id {
                    map.insert("parent_id".to_string(), json!(parent_id));
                }
            }
            "story_id" => {
                if let Some(story_id) = item.story_id {
                    map.insert("story_id".to_string(), json!(story_id));
                }
            }
            "points" => {
                if let Some(points) = item.points {
                    map.insert("points".to_string(), json!(points));
                }
            }
            _ => {}
        }
    }

    let replies = if include_children {
        item.children
            .as_ref()
            .map(|children| {
                children
                    .iter()
                    .filter(|child| matches!(child.r#type, Some(ItemType::Comment)))
                    .map(|child| comment_item_to_payload(child, comment_fields, true))
                    .collect::<Vec<Value>>()
            })
            .unwrap_or_default()
    } else {
        Vec::new()
    };

    map.insert("comments".to_string(), Value::Array(replies));

    Value::Object(map)
}

/// Response format. Concise is the compact shape.
const CONCISE_STORY_FIELDS: &[&str] = &["id", "title", "text"];
const CONCISE_COMMENT_FIELDS: &[&str] = &["text"];

/// Get field sets based on response_format
fn get_field_sets_for_format(
    args: &serde_json::Map<String, Value>,
    response_format: &str,
) -> (HashSet<String>, HashSet<String>) {
    if response_format == "concise" {
        (
            CONCISE_STORY_FIELDS.iter().map(|s| s.to_string()).collect(),
            CONCISE_COMMENT_FIELDS
                .iter()
                .map(|s| s.to_string())
                .collect(),
        )
    } else {
        parse_field_sets(args)
    }
}

/// Create concise story payload (minimal fields for token efficiency)
fn story_item_to_concise_payload(item: &HackerNewsItem) -> Value {
    let mut map = serde_json::Map::new();

    if let Some(id) = item.id {
        map.insert("id".to_string(), json!(id));
    }
    map.insert(
        "title".to_string(),
        json!(item.title.clone().unwrap_or_default()),
    );
    map.insert(
        "text".to_string(),
        json!(item.text.clone().unwrap_or_default()),
    );

    // Include comments but in concise form
    let comments = item
        .children
        .as_ref()
        .map(|children| {
            children
                .iter()
                .filter(|child| matches!(child.r#type, Some(ItemType::Comment)))
                .map(comment_item_to_concise_payload)
                .collect::<Vec<Value>>()
        })
        .unwrap_or_default();

    map.insert("comments".to_string(), Value::Array(comments));
    Value::Object(map)
}

/// Create concise comment payload
fn comment_item_to_concise_payload(item: &HackerNewsItem) -> Value {
    let mut map = serde_json::Map::new();

    map.insert(
        "text".to_string(),
        json!(item.text.clone().unwrap_or_default()),
    );

    let replies = item
        .children
        .as_ref()
        .map(|children| {
            children
                .iter()
                .filter(|child| matches!(child.r#type, Some(ItemType::Comment)))
                .map(comment_item_to_concise_payload)
                .collect::<Vec<Value>>()
        })
        .unwrap_or_default();

    map.insert("comments".to_string(), Value::Array(replies));
    Value::Object(map)
}

/// Flatten comments into concise format
fn flatten_comments_concise(item: &HackerNewsItem, out: &mut Vec<Value>) {
    if let Some(children) = &item.children {
        for child in children {
            if !matches!(child.r#type, Some(ItemType::Comment)) {
                continue;
            }
            out.push(json!({ "text": child.text.clone().unwrap_or_default() }));
            flatten_comments_concise(child, out);
        }
    }
}

fn story_as_comment_payload(item: &HackerNewsItem, comment_fields: &HashSet<String>) -> Value {
    let mut map = serde_json::Map::new();

    for field in COMMENT_FIELD_ORDER {
        if !comment_fields.contains(*field) {
            continue;
        }

        match *field {
            "id" => {
                if let Some(id) = item.id {
                    map.insert("id".to_string(), json!(id));
                }
            }
            "text" => {
                let combined = match (&item.title, &item.text) {
                    (Some(title), Some(text)) if !text.is_empty() => {
                        format!("{}\n\n{}", title, text)
                    }
                    (Some(title), _) => title.clone(),
                    (None, Some(text)) => text.clone(),
                    (None, None) => String::new(),
                };
                map.insert("text".to_string(), Value::String(combined));
            }
            "author" => {
                if let Some(author) = &item.author {
                    map.insert("author".to_string(), json!(author));
                }
            }
            "created_at" => {
                if let Some(created_at) = &item.created_at {
                    map.insert("created_at".to_string(), json!(created_at));
                }
            }
            "created_at_i" => {
                if let Some(created_at_i) = item.created_at_i {
                    map.insert("created_at_i".to_string(), json!(created_at_i));
                }
            }
            "story_id" => {
                if let Some(id) = item.id {
                    map.insert("story_id".to_string(), json!(id));
                }
            }
            "points" => {
                if let Some(points) = item.points {
                    map.insert("points".to_string(), json!(points));
                }
            }
            _ => {}
        }
    }

    map.insert("comments".to_string(), Value::Array(Vec::new()));

    Value::Object(map)
}

fn flatten_comment_values(
    item: &HackerNewsItem,
    comment_fields: &HashSet<String>,
    out: &mut Vec<Value>,
) {
    if let Some(children) = &item.children {
        for child in children {
            if !matches!(child.r#type, Some(ItemType::Comment)) {
                continue;
            }

            out.push(comment_item_to_payload(child, comment_fields, false));
            flatten_comment_values(child, comment_fields, out);
        }
    }
}

// Algolia search response structure
#[derive(Debug, Serialize, Deserialize)]
pub struct AlgoliaSearchResponse {
    pub ab_test_id: Option<i64>,
    #[serde(rename = "abTestVariantID")]
    pub ab_test_variant_id: Option<i64>,
    #[serde(rename = "aroundLatLng")]
    pub around_lat_lng: Option<String>,
    #[serde(rename = "automaticRadius")]
    pub automatic_radius: Option<String>,
    pub exhaustive: Option<ExhaustiveInfo>,
    #[serde(rename = "appliedRules")]
    pub applied_rules: Option<Vec<HashMap<String, Value>>>,
    #[serde(rename = "exhaustiveFacetsCount")]
    pub exhaustive_facets_count: Option<bool>,
    #[serde(rename = "exhaustiveNbHits")]
    pub exhaustive_nb_hits: Option<bool>,
    #[serde(rename = "exhaustiveTypo")]
    pub exhaustive_typo: Option<bool>,
    pub facets: Option<HashMap<String, HashMap<String, i64>>>,
    #[serde(rename = "facets_stats")]
    pub facets_stats: Option<HashMap<String, FacetStats>>,
    pub index: Option<String>,
    #[serde(rename = "indexUsed")]
    pub index_used: Option<String>,
    pub message: Option<String>,
    #[serde(rename = "nbSortedHits")]
    pub nb_sorted_hits: Option<i64>,
    #[serde(rename = "parsedQuery")]
    pub parsed_query: Option<String>,
    #[serde(rename = "processingTimeMS")]
    pub processing_time_ms: Option<i64>,
    #[serde(rename = "processingTimingsMS")]
    pub processing_timings_ms: Option<HashMap<String, Value>>,
    #[serde(rename = "queryAfterRemoval")]
    pub query_after_removal: Option<String>,
    pub redirect: Option<RedirectInfo>,
    #[serde(rename = "renderingContent")]
    pub rendering_content: Option<RenderingContent>,
    #[serde(rename = "serverTimeMS")]
    pub server_time_ms: Option<i64>,
    #[serde(rename = "serverUsed")]
    pub server_used: Option<String>,
    #[serde(rename = "userData")]
    pub user_data: Option<HashMap<String, Value>>,
    #[serde(rename = "queryID")]
    pub query_id: Option<String>,
    #[serde(rename = "_automaticInsights")]
    pub automatic_insights: Option<bool>,
    pub page: Option<i64>,
    #[serde(rename = "nbHits")]
    pub nb_hits: Option<i64>,
    #[serde(rename = "nbPages")]
    pub nb_pages: Option<i64>,
    #[serde(rename = "hitsPerPage")]
    pub hits_per_page: Option<i64>,
    pub hits: Option<Vec<AlgoliaHit>>,
    pub query: Option<String>,
    pub params: Option<String>,
}

impl Default for AlgoliaSearchResponse {
    fn default() -> Self {
        Self::new()
    }
}

impl AlgoliaSearchResponse {
    pub fn new() -> Self {
        AlgoliaSearchResponse {
            ab_test_id: None,
            ab_test_variant_id: None,
            around_lat_lng: None,
            automatic_radius: None,
            exhaustive: None,
            applied_rules: None,
            exhaustive_facets_count: None,
            exhaustive_nb_hits: None,
            exhaustive_typo: None,
            facets: None,
            facets_stats: None,
            index: None,
            index_used: None,
            message: None,
            nb_sorted_hits: None,
            parsed_query: None,
            processing_time_ms: None,
            processing_timings_ms: None,
            query_after_removal: None,
            redirect: None,
            rendering_content: None,
            server_time_ms: None,
            server_used: None,
            user_data: None,
            query_id: None,
            automatic_insights: None,
            page: None,
            nb_hits: None,
            nb_pages: None,
            hits_per_page: None,
            hits: None,
            query: None,
            params: None,
        }
    }
}

#[derive(Debug, Serialize, Deserialize)]
pub struct ExhaustiveInfo {
    #[serde(rename = "facetsCount")]
    pub facets_count: Option<bool>,
    #[serde(rename = "facetValues")]
    pub facet_values: Option<bool>,
    #[serde(rename = "nbHits")]
    pub nb_hits: Option<bool>,
    #[serde(rename = "rulesMatch")]
    pub rules_match: Option<bool>,
    pub typo: Option<bool>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct FacetStats {
    pub min: Option<f64>,
    pub max: Option<f64>,
    pub avg: Option<f64>,
    pub sum: Option<f64>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct RedirectInfo {
    pub index: Option<Vec<RedirectIndexItem>>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct RedirectIndexItem {
    pub source: Option<String>,
    pub dest: Option<String>,
    pub reason: Option<String>,
    pub succeed: Option<bool>,
    pub data: Option<RedirectData>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct RedirectData {
    #[serde(rename = "ruleObjectID")]
    pub rule_object_id: Option<String>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct RenderingContent {
    #[serde(rename = "facetOrdering")]
    pub facet_ordering: Option<FacetOrdering>,
    pub redirect: Option<RenderingRedirect>,
    pub widgets: Option<Widgets>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct FacetOrdering {
    pub facets: Option<FacetOrder>,
    pub values: Option<HashMap<String, FacetValueOrder>>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct FacetOrder {
    pub order: Option<Vec<String>>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct FacetValueOrder {
    pub order: Option<Vec<String>>,
    #[serde(rename = "sortRemainingBy")]
    pub sort_remaining_by: Option<String>,
    pub hide: Option<Vec<String>>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct RenderingRedirect {
    pub url: Option<String>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Widgets {
    pub banners: Option<Vec<Banner>>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Banner {
    pub image: Option<BannerImage>,
    pub link: Option<BannerLink>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct BannerImage {
    pub urls: Option<Vec<UrlItem>>,
    pub title: Option<String>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct UrlItem {
    pub url: Option<String>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct BannerLink {
    pub url: Option<String>,
}

// Remove AlgoliaHit and related structs

/// How a Hacker News request failed, kept typed so an item_v2 call can say transient,
/// rate_limited or permanent. Anywhere else it becomes the same `ConnectorError::Other` text as
/// before.
#[derive(Debug, Clone)]
pub(super) enum HnFetchError {
    Status {
        status: u16,
        retry_after_s: Option<u64>,
        body: String,
    },
    /// The request never got an answer: a timeout, a refused or dropped connection.
    Transport(String),
    /// The answer started and its body could not be read.
    Body(String),
    /// A 200 whose body is not the expected JSON.
    Parse(String),
}

impl HnFetchError {
    fn transport(error: reqwest::Error) -> Self {
        Self::Transport(error.to_string())
    }

    pub(super) fn status(&self) -> Option<u16> {
        match self {
            Self::Status { status, .. } => Some(*status),
            _ => None,
        }
    }

    /// 429 is rate_limited (with `Retry-After` seconds when sent); 5xx, timeouts, transport and
    /// unreadable bodies are transient; any other 4xx is permanent.
    pub(super) fn to_get_error(&self) -> GetError {
        let (class, retry_after_s, code) = match self {
            Self::Status {
                status: 429,
                retry_after_s,
                ..
            } => (
                GetErrorClass::RateLimited,
                *retry_after_s,
                "http_429".to_string(),
            ),
            Self::Status { status, .. } if *status >= 500 => {
                (GetErrorClass::Transient, None, format!("http_{status}"))
            }
            Self::Status { status, .. } => {
                (GetErrorClass::Permanent, None, format!("http_{status}"))
            }
            Self::Transport(_) => (GetErrorClass::Transient, None, "transport".to_string()),
            Self::Body(_) | Self::Parse(_) => {
                (GetErrorClass::Transient, None, "bad_body".to_string())
            }
        };
        GetError {
            class,
            retry_after_s,
            code: Some(code),
            message: Some(self.text()),
        }
    }
}

impl HnFetchError {
    fn text(&self) -> String {
        match self {
            Self::Status { status, body, .. } => {
                let status = reqwest::StatusCode::from_u16(*status)
                    .map(|s| s.to_string())
                    .unwrap_or_else(|_| status.to_string());
                format!("HTTP error {}: {}", status, body)
            }
            Self::Transport(e) => format!("Request error: {}", e),
            Self::Body(e) => format!("Response error: {}", e),
            Self::Parse(e) => format!("JSON parse error: {}", e),
        }
    }
}

impl From<HnFetchError> for ConnectorError {
    fn from(error: HnFetchError) -> Self {
        ConnectorError::Other(error.text())
    }
}

#[derive(Clone)]
pub struct HackerNewsConnector {
    client: HttpClient,
}

impl HackerNewsConnector {
    pub fn new() -> Result<Self, ConnectorError> {
        Ok(HackerNewsConnector {
            client: HttpClient::new(Egress::default(), |b| b.user_agent("rzn-tools/0.1.0"))?,
        })
    }

    // Helper: fetch JSON from URL
    async fn fetch_json(&self, url: &str) -> Result<Value, ConnectorError> {
        let res = self
            .client
            .get(url)
            .header("User-Agent", "rzn-tools/0.1.0")
            .send()
            .await
            .map_err(|e| ConnectorError::Other(format!("Request error: {}", e)))?;
        let json = res
            .json::<Value>()
            .await
            .map_err(|e| ConnectorError::Other(format!("JSON parse error: {}", e)))?;
        Ok(json)
    }

    // Helper: fetch typed response from URL
    async fn fetch_typed<T: for<'de> Deserialize<'de>>(
        &self,
        url: &str,
    ) -> Result<T, HnFetchError> {
        let res = self
            .client
            .get(url)
            .send()
            .await
            .map_err(HnFetchError::transport)?;

        let status = res.status();
        if !status.is_success() {
            let retry_after_s = res
                .headers()
                .get("Retry-After")
                .and_then(|v| v.to_str().ok())
                .and_then(|v| v.trim().parse::<u64>().ok());
            let body = res.text().await.unwrap_or_default();
            return Err(HnFetchError::Status {
                status: status.as_u16(),
                retry_after_s,
                body,
            });
        }

        let text = res
            .text()
            .await
            .map_err(|e| HnFetchError::Body(e.to_string()))?;

        serde_json::from_str(&text).map_err(|e| {
            HnFetchError::Parse(format!(
                "{} (url: {}, response: {}...)",
                e,
                url,
                text.chars().take(100).collect::<String>()
            ))
        })
    }

    // Helper: fetch Algolia search response from URL
    async fn fetch_algolia_search(&self, url: &str) -> Result<AlgoliaSearchResponse, HnFetchError> {
        self.fetch_typed(url).await
    }

    // Helper: fetch a Hacker News item by ID using Algolia API
    async fn get_item(&self, item_id: i64) -> Result<HackerNewsItem, HnFetchError> {
        let url = format!("https://hn.algolia.com/api/v1/items/{}", item_id);
        self.fetch_typed::<HackerNewsItem>(&url).await
    }

    // Helper: build a stub story item with just an ID
    fn story_stub(id: i64) -> HackerNewsItem {
        HackerNewsItem {
            id: Some(id),
            author: None,
            created_at: None,
            created_at_i: None,
            r#type: Some(ItemType::Story),
            text: None,
            title: None,
            url: None,
            points: None,
            parent_id: None,
            story_id: None,
            options: None,
            children: None,
        }
    }

    // Helper: fetch top stories
    async fn get_top_stories_list(&self) -> Result<Vec<HackerNewsItem>, HnFetchError> {
        let url = "https://hacker-news.firebaseio.com/v0/topstories.json";
        let ids: Vec<i64> = self.fetch_typed(url).await?;
        Ok(ids.into_iter().map(Self::story_stub).collect())
    }

    // Helper: fetch new stories
    async fn get_new_stories_list(&self) -> Result<Vec<HackerNewsItem>, HnFetchError> {
        let url = "https://hn.algolia.com/api/v1/search_by_date?tags=story";
        let response = self.fetch_algolia_search(url).await?;
        Ok(self.hits_to_items(response.hits.unwrap_or_default()))
    }

    // Helper: fetch best stories (front page sorted by points)
    async fn get_best_stories_list(&self) -> Result<Vec<HackerNewsItem>, HnFetchError> {
        let url = "https://hn.algolia.com/api/v1/search?tags=front_page&hitsPerPage=50";
        let response = self.fetch_algolia_search(url).await?;
        let mut items = self.hits_to_items(response.hits.unwrap_or_default());
        // Sort by points descending for "best"
        items.sort_by_key(|item| std::cmp::Reverse(item.points.unwrap_or(0)));
        Ok(items)
    }

    // Helper: fetch ask stories
    async fn get_ask_stories_list(&self) -> Result<Vec<HackerNewsItem>, HnFetchError> {
        let url = "https://hn.algolia.com/api/v1/search_by_date?tags=ask_hn";
        let response = self.fetch_algolia_search(url).await?;
        Ok(self.hits_to_items(response.hits.unwrap_or_default()))
    }

    // Helper: fetch show stories
    async fn get_show_stories_list(&self) -> Result<Vec<HackerNewsItem>, HnFetchError> {
        let url = "https://hn.algolia.com/api/v1/search_by_date?tags=show_hn";
        let response = self.fetch_algolia_search(url).await?;
        Ok(self.hits_to_items(response.hits.unwrap_or_default()))
    }

    // Helper: fetch job stories
    async fn get_job_stories_list(&self) -> Result<Vec<HackerNewsItem>, HnFetchError> {
        let url = "https://hn.algolia.com/api/v1/search_by_date?tags=job";
        let response = self.fetch_algolia_search(url).await?;
        Ok(self.hits_to_items(response.hits.unwrap_or_default()))
    }

    // Helper: convert Algolia hits to HackerNewsItems
    fn hits_to_items(&self, hits: Vec<AlgoliaHit>) -> Vec<HackerNewsItem> {
        hits.into_iter()
            .filter_map(|hit| {
                if let Some(id) = hit.object_id.and_then(|id| id.parse().ok()) {
                    Some(HackerNewsItem {
                        id: Some(id),
                        author: hit.author,
                        created_at: hit.created_at,
                        created_at_i: hit.created_at_i,
                        r#type: Some(ItemType::Story),
                        text: hit.story_text.or(hit.comment_text),
                        title: hit.title,
                        url: hit.url,
                        points: hit.points,
                        parent_id: hit.parent_id,
                        story_id: hit.story_id,
                        options: None,
                        children: None,
                    })
                } else {
                    None
                }
            })
            .collect()
    }
}

// Helper function to flatten comments recursively
#[async_trait]
impl Connector for HackerNewsConnector {
    fn name(&self) -> &'static str {
        "hackernews"
    }

    fn description(&self) -> &'static str {
        "A connector for interacting with Hacker News via Firebase and Algolia search API."
    }

    fn display_name(&self) -> &'static str {
        "Hacker News"
    }

    fn icon(&self) -> &'static str {
        "hackernews"
    }

    fn categories(&self) -> Vec<&'static str> {
        vec!["news", "tech", "social"]
    }

    fn requires_auth(&self) -> bool {
        false
    }

    fn url_patterns(&self) -> Vec<URLPatternSpec> {
        vec![URLPatternSpec {
            pattern: r"(?:https?://)?news\.ycombinator\.com/item\?id=(\d+)".to_string(),
            default_tool: "get_thread".to_string(),
            description: "Fetch a Hacker News story by ID".to_string(),
            param_extraction: vec![URLParamExtraction {
                capture_group: 1,
                param_name: "id".to_string(),
                use_full_url: false,
            }],
        }]
    }

    async fn set_auth_details(&mut self, details: AuthDetails) -> Result<(), ConnectorError> {
        // No auth for the public Hacker News APIs; a connection may still set a proxy.
        self.client.apply_auth(&details)
    }

    async fn test_auth(&self) -> Result<(), ConnectorError> {
        // Test connectivity by fetching maxitem
        let _ = self
            .fetch_json("https://hacker-news.firebaseio.com/v0/maxitem.json")
            .await?;
        Ok(())
    }

    async fn list_tools(
        &self,
        _request: Option<PaginatedRequestParam>,
    ) -> Result<ListToolsResult, ConnectorError> {
        let tools = vec![
            Tool {
                name: Cow::Borrowed("describe"),
                title: Some("Describe For Ingestion".into()),
                description: Some(Cow::Borrowed(
                    "What this connector gives an index: the thread kind, its identity (the story id; a new reply never changes it), its feed listing, the list tool (list_threads) and the get tool (get_thread), both taking output_format item_v2. A listing entry's comment count (marker and counts.comments) is a change hint only: a changed count means re-read, an equal count never proves the text is unchanged. Takes no arguments. Returns rzn.describe/v2.",
                )),
                input_schema: Arc::new(
                    json!({"type": "object", "properties": {}, "_meta": {"category": "describe", "supports_output_format": false}})
                        .as_object()
                        .cloned()
                        .unwrap_or_default(),
                ),
                output_schema: Some(Arc::new(
                    crate::item::description_schema()
                        .as_object()
                        .cloned()
                        .unwrap_or_default(),
                )),
                annotations: Some(ToolAnnotations::new().read_only(true).open_world(false)),
                icons: None,
            },
            Tool {
                name: Cow::Borrowed("get_thread"),
                title: None,
                description: Some(Cow::Borrowed(
                    "Fetch a Hacker News thread by ID or URL. Default output is compact, plain-text, and comment-limited for LLM use.",
                )),
                input_schema: Arc::new(json!({
                    "type": "object",
                    "properties": {
                        "item_ref": { "type": "string", "description": "Normalized item_ref (for example hackernews:story:8863)." },
                        "url": { "type": "string", "description": "Hacker News item URL (for example https://news.ycombinator.com/item?id=8863)." },
                        "id": { "type": ["integer", "string"], "description": "Hacker News item ID. Numeric strings are accepted." },
                        "max_comments": { "type": ["integer", "string"], "description": "Maximum number of comments to include in compact output. Numeric strings are accepted.", "default": 20, "minimum": 0, "maximum": 500 },
                        "flatten": { "type": "boolean", "description": "Flatten comments into a single ordered list. Compact output always uses a flat list.", "default": true },
                        "response_format": {
                            "type": "string",
                            "enum": ["compact", "concise", "detailed"],
                            "description": "'compact' is the LLM-friendly default. 'concise' returns a small nested shape. 'detailed' includes metadata fields.",
                            "default": "compact"
                        },
                        "output_format": {
                            "type": "string",
                            "enum": ["raw", "item_v2", "display_v1"],
                            "description": "Default raw. Use item_v2 for ingestion pipelines. Use display_v1 for UI-friendly output.",
                            "default": "raw"
                        },
                        "storyFields": {
                            "type": ["array", "string"],
                            "items": { "type": "string" },
                            "description": "Optional story fields for detailed output. Prefix with '-' to remove defaults."
                        },
                        "commentFields": {
                            "type": ["array", "string"],
                            "items": { "type": "string" },
                            "description": "Optional comment fields for detailed output. Prefix with '-' to remove defaults."
                        }
                    },
                    "examples": [
                        {
                            "description": "Compact thread by URL",
                            "input": { "url": "https://news.ycombinator.com/item?id=8863" }
                        },
                        {
                            "description": "Compact thread with more comments",
                            "input": { "id": 8863, "max_comments": 50, "response_format": "compact" }
                        }
                    ],
                    "_meta": {
                        "category": "read",
                        "tags": ["news", "tech", "social", "thread"],
                        "auth_required": false,
                        "supports_output_format": true,
                        "supports_cursor": false
                    }
                }).as_object().expect("Schema object").clone()),
                output_schema: None,
                annotations: None,
                icons: None,
            },
            Tool {
                name: Cow::Borrowed("search"),
                title: None,
                description: Some(Cow::Borrowed(
                    "Search Hacker News threads by relevance. Default output is compact and LLM-friendly.",
                )),
                input_schema: Arc::new(json!({
                    "type": "object",
                    "properties": {
                        "query": { "type": "string", "description": "Search query." },
                        "page": { "type": "integer", "description": "Result page number.", "default": 0 },
                        "limit": { "type": "integer", "description": "Maximum number of results.", "default": 10, "minimum": 1, "maximum": 100 },
                        "tags": { "type": "string", "description": "Optional Algolia tags filter." },
                        "numericFilters": { "type": "string", "description": "Optional Algolia numeric filters." },
                        "cursor": {
                            "type": ["string", "null"],
                            "description": "Opaque pagination cursor from a previous normalized response."
                        },
                        "response_format": {
                            "type": "string",
                            "enum": ["compact", "detailed"],
                            "description": "'compact' returns a clean list of thread summaries. 'detailed' returns the full Algolia payload.",
                            "default": "compact"
                        },
                        "output_format": {
                            "type": "string",
                            "enum": ["raw", "item_v2", "display_v1"],
                            "description": "Default raw. Use item_v2 for ingestion pipelines. Use display_v1 for UI-friendly output.",
                            "default": "raw"
                        }
                    },
                    "required": ["query"],
                    "examples": [
                        {
                            "description": "Search for Rust discussions",
                            "input": { "query": "rust", "limit": 10 }
                        }
                    ],
                    "_meta": {
                        "category": "search",
                        "tags": ["news", "tech", "social", "thread"],
                        "auth_required": false,
                        "supports_output_format": true,
                        "supports_cursor": true
                    }
                }).as_object().expect("Schema object").clone()),
                output_schema: None,
                annotations: None,
                icons: None,
            },
            Tool {
                name: Cow::Borrowed("search_recent"),
                title: None,
                description: Some(Cow::Borrowed(
                    "Search recent Hacker News threads in reverse chronological order. Default output is compact and LLM-friendly.",
                )),
                input_schema: Arc::new(json!({
                    "type": "object",
                    "properties": {
                        "query": { "type": "string", "description": "Search query." },
                        "page": { "type": "integer", "description": "Result page number.", "default": 0 },
                        "limit": { "type": "integer", "description": "Maximum number of results.", "default": 10, "minimum": 1, "maximum": 100 },
                        "tags": { "type": "string", "description": "Optional Algolia tags filter." },
                        "numericFilters": { "type": "string", "description": "Optional Algolia numeric filters." },
                        "cursor": {
                            "type": ["string", "null"],
                            "description": "Opaque pagination cursor from a previous normalized response."
                        },
                        "response_format": {
                            "type": "string",
                            "enum": ["compact", "detailed"],
                            "description": "'compact' returns a clean list of thread summaries. 'detailed' returns the full Algolia payload.",
                            "default": "compact"
                        },
                        "output_format": {
                            "type": "string",
                            "enum": ["raw", "item_v2", "display_v1"],
                            "description": "Default raw. Use item_v2 for ingestion pipelines. Use display_v1 for UI-friendly output.",
                            "default": "raw"
                        }
                    },
                    "required": ["query"],
                    "examples": [
                        {
                            "description": "Recent AI threads",
                            "input": { "query": "ai agents", "limit": 10 }
                        }
                    ],
                    "_meta": {
                        "category": "search",
                        "tags": ["news", "tech", "social", "thread"],
                        "auth_required": false,
                        "supports_output_format": true,
                        "supports_cursor": true
                    }
                }).as_object().expect("Schema object").clone()),
                output_schema: None,
                annotations: None,
                icons: None,
            },
            Tool {
                name: Cow::Borrowed("list_threads"),
                title: None,
                description: Some(Cow::Borrowed(
                    "List top/new/best/ask/show/job threads. Default output is compact and LLM-friendly.",
                )),
                input_schema: Arc::new(json!({
                    "type": "object",
                    "properties": {
                        "feed": {
                            "type": "string",
                            "enum": ["top", "new", "best", "ask", "show", "job"],
                            "description": "Canonical feed name.",
                            "default": "top"
                        },
                        "limit": { "type": "integer", "description": "Maximum number of threads to return.", "default": 10, "minimum": 1, "maximum": 100 },
                        "cursor": {
                            "type": ["string", "null"],
                            "description": "Opaque pagination cursor from a previous normalized response."
                        },
                        "response_format": {
                            "type": "string",
                            "enum": ["compact", "concise", "detailed"],
                            "description": "'compact' returns a clean list of thread summaries.",
                            "default": "compact"
                        },
                        "output_format": {
                            "type": "string",
                            "enum": ["raw", "item_v2", "display_v1"],
                            "description": "Default raw. Use item_v2 for ingestion pipelines. Use display_v1 for UI-friendly output.",
                            "default": "raw"
                        },
                        "storyFields": {
                            "type": ["array", "string"],
                            "items": { "type": "string" },
                            "description": "Optional story fields for detailed output. Prefix with '-' to remove defaults."
                        },
                        "commentFields": {
                            "type": ["array", "string"],
                            "items": { "type": "string" },
                            "description": "Optional comment fields for detailed output. Prefix with '-' to remove defaults."
                        }
                    },
                    "examples": [
                        {
                            "description": "Top threads",
                            "input": { "feed": "top", "limit": 10 }
                        }
                    ],
                    "_meta": {
                        "category": "list",
                        "tags": ["news", "tech", "social", "thread"],
                        "auth_required": false,
                        "supports_output_format": true,
                        "supports_cursor": true
                    }
                }).as_object().expect("Schema object").clone()),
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
        let name = request.name.as_ref();
        let args = request.arguments.unwrap_or_default();
        match name {
            "describe" => structured_result(&item_v2::description()),
            "search" => {
                let output_format = parse_output_format(&args)?;
                let response_format = parse_hn_response_format(&args, "compact");
                let query = args.get("query").and_then(|v| v.as_str()).ok_or(
                    ConnectorError::InvalidParams("Missing 'query' parameter".to_string()),
                )?;
                let cursor = match args.get("cursor") {
                    None | Some(Value::Null) => None,
                    Some(Value::String(s)) => {
                        Some(ingest::decode_cursor::<HnPageCursor>(s).ok_or_else(|| {
                            ConnectorError::InvalidParams("Invalid cursor".to_string())
                        })?)
                    }
                    _ => {
                        return Err(ConnectorError::InvalidParams(
                            "cursor must be a string or null".to_string(),
                        ))
                    }
                };
                let page = cursor
                    .as_ref()
                    .map(|c| c.page)
                    .unwrap_or_else(|| args.get("page").and_then(parse_i64_arg).unwrap_or(0));
                let hits_per_page = args
                    .get("limit")
                    .and_then(parse_i64_arg)
                    .unwrap_or(20)
                    .clamp(1, 100);

                // Build the base URL
                let mut url = format!(
                    "https://hn.algolia.com/api/v1/search?query={}&page={}&hitsPerPage={}",
                    urlencoding::encode(query),
                    page,
                    hits_per_page
                );

                // Add tags if provided
                if let Some(tags) = args.get("tags").and_then(|v| v.as_str()) {
                    url.push_str(&format!("&tags={}", urlencoding::encode(tags)));
                } else {
                    // Default to story tag if no tags specified
                    //   url.push_str("&tags=story");
                }
                //   if let Some(dateRange) = args.get("dateRange").and_then(|v| v.as_str()) {
                //       url.push_str(&format!("&dateRange={}", urlencoding::encode(dateRange)));
                //   } else {
                //       // Default to last 30 days if no date range specified
                //       url.push_str("&dateRange=all");
                //   }
                // Add numeric filters if provided
                if let Some(numeric_filters) = args.get("numericFilters").and_then(|v| v.as_str()) {
                    url.push_str(&format!(
                        "&numericFilters={}",
                        urlencoding::encode(numeric_filters)
                    ));
                }

                tracing::debug!(url = %url, "Executing Hacker News search");
                let result: AlgoliaSearchResponse = match self.fetch_algolia_search(&url).await {
                    Ok(result) => result,
                    Err(e) if output_format == OutputFormat::ItemV2 => {
                        return structured_result(&item_v2::failed_page(Vec::new(), &e));
                    }
                    Err(e) => return Err(e.into()),
                };
                if output_format == OutputFormat::ItemV2 {
                    let hits = result.hits.clone().unwrap_or_default();
                    let items: Vec<_> = hits.iter().filter_map(item_v2::hit_entry).collect();

                    let page_out = item_v2::search_page(items, hits_per_page, &result, |next| {
                        ingest::encode_cursor(&HnPageCursor { page: next }).ok()
                    });
                    return structured_result(&page_out);
                }

                if response_format == "compact" {
                    let items = result
                        .hits
                        .clone()
                        .unwrap_or_default()
                        .into_iter()
                        .filter_map(|hit| compact_hit_payload(&hit))
                        .collect::<Vec<_>>();
                    let payload = json!({
                        "query": query,
                        "page": page,
                        "limit": hits_per_page,
                        "total": result.nb_hits.unwrap_or(items.len() as i64),
                        "has_more": result
                            .nb_pages
                            .zip(result.page)
                            .map(|(pages, current_page)| current_page + 1 < pages)
                            .unwrap_or(false),
                        "items": items
                    });
                    let text = serde_json::to_string(&payload)?;
                    return structured_result_with_text(&payload, Some(text));
                }

                let text = serde_json::to_string(&result)?;
                Ok(structured_result_with_text(&result, Some(text))?)
            }
            "search_recent" => {
                let output_format = parse_output_format(&args)?;
                let response_format = parse_hn_response_format(&args, "compact");
                let query = args.get("query").and_then(|v| v.as_str()).ok_or(
                    ConnectorError::InvalidParams("Missing 'query' parameter".to_string()),
                )?;
                let cursor = match args.get("cursor") {
                    None | Some(Value::Null) => None,
                    Some(Value::String(s)) => {
                        Some(ingest::decode_cursor::<HnPageCursor>(s).ok_or_else(|| {
                            ConnectorError::InvalidParams("Invalid cursor".to_string())
                        })?)
                    }
                    _ => {
                        return Err(ConnectorError::InvalidParams(
                            "cursor must be a string or null".to_string(),
                        ))
                    }
                };
                let page = cursor
                    .as_ref()
                    .map(|c| c.page)
                    .unwrap_or_else(|| args.get("page").and_then(parse_i64_arg).unwrap_or(0));
                let hits_per_page = args
                    .get("limit")
                    .and_then(parse_i64_arg)
                    .unwrap_or(20)
                    .clamp(1, 100);

                // Build the base URL
                let mut url = format!(
                    "https://hn.algolia.com/api/v1/search_by_date?query={}&page={}&hitsPerPage={}",
                    urlencoding::encode(query),
                    page,
                    hits_per_page
                );

                // Add tags if provided
                if let Some(tags) = args.get("tags").and_then(|v| v.as_str()) {
                    url.push_str(&format!("&tags={}", urlencoding::encode(tags)));
                } else {
                    // Default to story tag if no tags specified
                    url.push_str("&tags=story");
                }

                // Add numeric filters if provided
                if let Some(numeric_filters) = args.get("numericFilters").and_then(|v| v.as_str()) {
                    url.push_str(&format!(
                        "&numericFilters={}",
                        urlencoding::encode(numeric_filters)
                    ));
                }

                let result: AlgoliaSearchResponse = match self.fetch_algolia_search(&url).await {
                    Ok(result) => result,
                    Err(e) if output_format == OutputFormat::ItemV2 => {
                        return structured_result(&item_v2::failed_page(Vec::new(), &e));
                    }
                    Err(e) => return Err(e.into()),
                };
                if output_format == OutputFormat::ItemV2 {
                    let hits = result.hits.clone().unwrap_or_default();
                    let items: Vec<_> = hits.iter().filter_map(item_v2::hit_entry).collect();

                    let page_out = item_v2::search_page(items, hits_per_page, &result, |next| {
                        ingest::encode_cursor(&HnPageCursor { page: next }).ok()
                    });
                    return structured_result(&page_out);
                }

                if response_format == "compact" {
                    let items = result
                        .hits
                        .clone()
                        .unwrap_or_default()
                        .into_iter()
                        .filter_map(|hit| compact_hit_payload(&hit))
                        .collect::<Vec<_>>();
                    let payload = json!({
                        "query": query,
                        "page": page,
                        "limit": hits_per_page,
                        "total": result.nb_hits.unwrap_or(items.len() as i64),
                        "has_more": result
                            .nb_pages
                            .zip(result.page)
                            .map(|(pages, current_page)| current_page + 1 < pages)
                            .unwrap_or(false),
                        "items": items
                    });
                    let text = serde_json::to_string(&payload)?;
                    return structured_result_with_text(&payload, Some(text));
                }

                let text = serde_json::to_string(&result)?;
                Ok(structured_result_with_text(&result, Some(text))?)
            }
            "list_threads" => {
                let output_format = parse_output_format(&args)?;
                let story_type = args.get("feed").and_then(|v| v.as_str()).unwrap_or("top");
                let limit = args
                    .get("limit")
                    .and_then(parse_usize_arg)
                    .unwrap_or(10)
                    .max(1);
                let cursor = match args.get("cursor") {
                    None | Some(Value::Null) => None,
                    Some(Value::String(s)) => {
                        Some(ingest::decode_cursor::<HnStoriesCursor>(s).ok_or_else(|| {
                            ConnectorError::InvalidParams("Invalid cursor".to_string())
                        })?)
                    }
                    _ => {
                        return Err(ConnectorError::InvalidParams(
                            "cursor must be a string or null".to_string(),
                        ))
                    }
                };
                let start_index = if let Some(c) = cursor {
                    if c.limit != limit {
                        return Err(ConnectorError::InvalidParams(
                            "cursor does not match limit".to_string(),
                        ));
                    }
                    if c.story_type != story_type {
                        return Err(ConnectorError::InvalidParams(
                            "cursor does not match story_type".to_string(),
                        ));
                    }
                    c.offset
                } else {
                    0
                };
                let response_format = if name == "list_threads" {
                    parse_hn_response_format(&args, "compact")
                } else {
                    parse_hn_response_format(&args, "concise")
                };

                // Get story IDs based on type
                let listed = match story_type {
                    "top" => self.get_top_stories_list().await,
                    "new" => self.get_new_stories_list().await,
                    "best" => self.get_best_stories_list().await,
                    "ask" => self.get_ask_stories_list().await,
                    "show" => self.get_show_stories_list().await,
                    "job" => self.get_job_stories_list().await,
                    _ => {
                        return Err(ConnectorError::InvalidParams(format!(
                            "Invalid story_type '{}'. Valid types: top, new, best, ask, show, job",
                            story_type
                        )));
                    }
                };
                let story_ids = match listed {
                    Ok(ids) => ids,
                    Err(e) if output_format == OutputFormat::ItemV2 => {
                        return structured_result(&item_v2::failed_page(Vec::new(), &e));
                    }
                    Err(e) => return Err(e.into()),
                };

                // Fetch details for each story up to the limit
                let has_more = start_index + limit < story_ids.len();
                let next_cursor = if has_more {
                    ingest::encode_cursor(&HnStoriesCursor {
                        offset: start_index + limit,
                        limit,
                        story_type: story_type.to_string(),
                    })
                    .ok()
                } else {
                    None
                };

                if output_format == OutputFormat::ItemV2 {
                    let mut items = Vec::new();
                    for item in story_ids.iter().skip(start_index).take(limit) {
                        if let Some(id) = item.id {
                            match self.get_item(id).await {
                                Ok(story) => items.push(item_v2::story_entry(id, &story)),
                                Err(e) => {
                                    return structured_result(&item_v2::failed_page(items, &e));
                                }
                            }
                        }
                    }

                    // Only `top` is the whole list Hacker News holds (its 500 ids). The other
                    // feeds come from a search call that returns one capped window, so the end
                    // of that window is a cut, not the end of the listing.
                    let page = match next_cursor {
                        Some(cursor) => ItemsPage::new(items, Some(cursor), Listing::Feed),
                        None if story_type == "top" => ItemsPage::new(items, None, Listing::Feed),
                        None => ItemsPage::stopped(items, Listing::Feed, StopReason::Limit),
                    };
                    return structured_result(&page);
                }

                if response_format == "compact" {
                    let mut items = Vec::new();
                    for item in story_ids.iter().skip(start_index).take(limit) {
                        if let Some(id) = item.id {
                            let story = self.get_item(id).await?;
                            items.push(compact_story_payload(&story));
                        }
                    }

                    let payload = json!({
                        "feed": story_type,
                        "limit": limit,
                        "has_more": has_more,
                        "items": items
                    });
                    let text = serde_json::to_string(&payload)?;
                    return structured_result_with_text(&payload, Some(text));
                }

                let mut stories = Vec::new();
                for item in story_ids.iter().skip(start_index).take(limit) {
                    if let Some(id) = item.id {
                        let story = self.get_item(id).await?;
                        let payload = if response_format == "concise" {
                            story_item_to_concise_payload(&story)
                        } else {
                            let (story_fields, comment_fields) =
                                get_field_sets_for_format(&args, &response_format);
                            story_item_to_payload(&story, &story_fields, &comment_fields)
                        };
                        stories.push(payload);
                    }
                }

                let text = serde_json::to_string(&stories)?;
                Ok(structured_result_with_text(&stories, Some(text))?)
            }
            "get_thread" => {
                let id = resolve_hn_id(&args)?;
                let flatten = args
                    .get("flatten")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                let response_format = parse_hn_response_format(&args, "compact");
                let output_format = parse_output_format(&args)?;
                let max_comments = parse_bounded_usize(&args, "max_comments", 20, 0, 500);

                // Use the Algolia items endpoint directly
                let url = format!("https://hn.algolia.com/api/v1/items/{}", id);
                let fetched = self.fetch_typed::<HackerNewsItem>(&url).await;

                if output_format == OutputFormat::ItemV2 {
                    return match fetched {
                        Ok(story) => structured_result(&item_v2::thread_item(id, &story)),
                        Err(e) if e.status() == Some(404) => {
                            let official = self
                                .fetch_typed::<Option<Value>>(&format!(
                                    "https://hacker-news.firebaseio.com/v0/item/{id}.json"
                                ))
                                .await;
                            structured_result(&item_v2::absent_thread(id, &e, official))
                        }
                        Err(e) => structured_result(&item_v2::failed_thread(id, &e)),
                    };
                }
                let result = fetched?;

                if response_format == "compact" {
                    let payload = compact_thread_payload(&result, max_comments);
                    let text = serde_json::to_string(&payload)?;
                    return structured_result_with_text(&payload, Some(text));
                }

                if response_format == "concise" {
                    if flatten {
                        // Concise + flatten: just text content as flat list
                        let mut flattened = vec![json!({
                            "title": result.title.clone().unwrap_or_default(),
                            "text": result.text.clone().unwrap_or_default()
                        })];
                        flatten_comments_concise(&result, &mut flattened);
                        let text = serde_json::to_string(&flattened)?;
                        Ok(structured_result_with_text(&flattened, Some(text))?)
                    } else {
                        // Concise nested
                        let payload = story_item_to_concise_payload(&result);
                        let text = serde_json::to_string(&payload)?;
                        Ok(structured_result_with_text(&payload, Some(text))?)
                    }
                } else {
                    // Detailed format (original behavior)
                    let (story_fields, comment_fields) =
                        get_field_sets_for_format(&args, &response_format);
                    if flatten {
                        let mut flattened_payload = Vec::new();
                        flattened_payload.push(story_as_comment_payload(&result, &comment_fields));
                        flatten_comment_values(&result, &comment_fields, &mut flattened_payload);
                        let text = serde_json::to_string(&flattened_payload)?;
                        Ok(structured_result_with_text(&flattened_payload, Some(text))?)
                    } else {
                        let payload =
                            story_item_to_payload(&result, &story_fields, &comment_fields);
                        let text = serde_json::to_string(&payload)?;
                        Ok(structured_result_with_text(&payload, Some(text))?)
                    }
                }
            }
            _ => Err(ConnectorError::ToolNotFound),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;

    fn sample_thread() -> HackerNewsItem {
        HackerNewsItem {
            id: Some(100),
            author: Some("pg".to_string()),
            created_at: Some("2026-01-01T00:00:00Z".to_string()),
            created_at_i: None,
            r#type: Some(ItemType::Story),
            text: Some("<p>Hello <i>HN</i></p>".to_string()),
            title: Some("Test thread".to_string()),
            url: Some("https://example.com".to_string()),
            points: Some(42),
            parent_id: None,
            story_id: None,
            options: None,
            children: Some(vec![
                HackerNewsItem {
                    id: Some(101),
                    author: Some("alice".to_string()),
                    created_at: Some("2026-01-01T00:01:00Z".to_string()),
                    created_at_i: None,
                    r#type: Some(ItemType::Comment),
                    text: Some("<p>First</p>".to_string()),
                    title: None,
                    url: None,
                    points: Some(3),
                    parent_id: Some(100),
                    story_id: Some(100),
                    options: None,
                    children: None,
                },
                HackerNewsItem {
                    id: Some(102),
                    author: Some("bob".to_string()),
                    created_at: Some("2026-01-01T00:02:00Z".to_string()),
                    created_at_i: None,
                    r#type: Some(ItemType::Comment),
                    text: Some("<p>Second</p>".to_string()),
                    title: None,
                    url: None,
                    points: Some(4),
                    parent_id: Some(100),
                    story_id: Some(100),
                    options: None,
                    children: Some(vec![HackerNewsItem {
                        id: Some(103),
                        author: Some("carol".to_string()),
                        created_at: Some("2026-01-01T00:03:00Z".to_string()),
                        created_at_i: None,
                        r#type: Some(ItemType::Comment),
                        text: Some("<p>Reply</p>".to_string()),
                        title: None,
                        url: None,
                        points: Some(1),
                        parent_id: Some(102),
                        story_id: Some(100),
                        options: None,
                        children: None,
                    }]),
                },
            ]),
        }
    }

    #[tokio::test]
    async fn rejects_invalid_proxy_url() {
        let mut connector = HackerNewsConnector::new().unwrap();
        let mut details = AuthDetails::new();
        details.insert("proxy_url".to_string(), "not a url".to_string());

        let err =
            <HackerNewsConnector as crate::Connector>::set_auth_details(&mut connector, details)
                .await
                .unwrap_err();
        match err {
            ConnectorError::InvalidParams(_) => {}
            other => panic!("expected InvalidParams, got: {other:?}"),
        }
    }

    #[test]
    fn compact_thread_payload_limits_and_cleans_comments() {
        let payload = compact_thread_payload(&sample_thread(), 2);
        let obj = payload.as_object().expect("object");

        assert_eq!(obj.get("total_comments").and_then(Value::as_u64), Some(3));
        assert_eq!(
            obj.get("returned_comments").and_then(Value::as_u64),
            Some(2)
        );
        assert_eq!(obj.get("truncated").and_then(Value::as_bool), Some(true));
        assert_eq!(obj.get("text").and_then(Value::as_str), Some("Hello HN"));

        let comments = obj
            .get("comments")
            .and_then(Value::as_array)
            .expect("comments array");
        assert_eq!(comments.len(), 2);
        assert_eq!(
            comments[0].get("text").and_then(Value::as_str),
            Some("First")
        );
        assert_eq!(
            comments[1].get("text").and_then(Value::as_str),
            Some("Second")
        );
    }

    #[test]
    fn resolve_hn_id_accepts_numeric_strings() {
        let args = json!({ "id": "47712656" })
            .as_object()
            .expect("args object")
            .clone();
        assert_eq!(resolve_hn_id(&args).expect("string id"), 47_712_656);
    }

    #[test]
    fn parse_bounded_usize_accepts_numeric_strings() {
        let args = json!({ "max_comments": "25" })
            .as_object()
            .expect("args object")
            .clone();
        assert_eq!(parse_bounded_usize(&args, "max_comments", 20, 0, 500), 25);
    }

    #[tokio::test]
    async fn tool_schema_advertises_string_friendly_id_inputs() {
        let connector = HackerNewsConnector::new().unwrap();
        let tools = connector.list_tools(None).await.expect("list tools").tools;

        for tool_name in ["get_thread"] {
            let tool = tools
                .iter()
                .find(|tool| tool.name.as_ref() == tool_name)
                .unwrap_or_else(|| panic!("missing tool {tool_name}"));
            let props = tool
                .input_schema
                .get("properties")
                .and_then(Value::as_object)
                .expect("schema properties");

            let id_types = props
                .get("id")
                .and_then(|value| value.get("type"))
                .expect("id type");
            let has_string_type = |value: &Value| {
                value
                    .as_array()
                    .is_some_and(|types| types.iter().any(|entry| entry.as_str() == Some("string")))
            };

            assert!(
                has_string_type(id_types),
                "{tool_name} id schema should accept strings"
            );
        }
    }

    // ---- TAC-T-0003 -------------------------------------------------------------------------

    fn with_reply(mut thread: HackerNewsItem) -> HackerNewsItem {
        let mut reply = thread.children.as_ref().unwrap()[0].clone();
        reply.id = Some(104);
        reply.text = Some("<p>A late reply</p>".to_string());
        thread.children.as_mut().unwrap().push(reply);
        thread
    }

    fn structured(result: CallToolResult) -> Value {
        result.structured_content.expect("structured content")
    }

    /// A1: describe names a list and a get tool that exist, accept item_v2 and resolve a key
    /// that describe's own identity rule produced.
    #[tokio::test]
    async fn describe_binds_list_and_get_to_callable_tools() {
        let connector = HackerNewsConnector::new().unwrap();
        let tools = connector.list_tools(None).await.unwrap().tools;
        let by_name = |name: &str| {
            tools
                .iter()
                .find(|t| t.name == name)
                .unwrap_or_else(|| panic!("describe names {name}, which is not a tool"))
        };

        let described = structured(
            connector
                .call_tool(CallToolRequestParam {
                    name: "describe".into(),
                    arguments: None,
                })
                .await
                .unwrap(),
        );
        assert_eq!(described["type"], "rzn.describe/v2");
        let kind = &described["kinds"][0];
        assert_eq!(kind["kind"], "thread");
        assert_eq!(kind["get_tool"], "get_thread");
        assert_eq!(kind["listing"], "feed");
        assert_eq!(kind["identity"], "hackernews:item:<story id>");
        let change_types = kind["change_types"].as_array().unwrap();
        assert!(change_types.iter().any(|c| c == "edited"));

        for named in ["list_tool", "get_tool"] {
            let tool = by_name(kind[named].as_str().unwrap());
            let schema = serde_json::Value::Object((*tool.input_schema).clone());
            let formats = &schema["properties"]["output_format"]["enum"];
            assert!(
                formats.as_array().unwrap().iter().any(|f| f == "item_v2"),
                "{named} does not take item_v2"
            );
        }
        let get_schema = serde_json::Value::Object((*by_name("get_thread").input_schema).clone());
        assert!(get_schema["properties"]["item_ref"].is_object());
        let list_schema =
            serde_json::Value::Object((*by_name("list_threads").input_schema).clone());
        assert!(list_schema["properties"]["feed"].is_object());
        assert!(list_schema["properties"]["cursor"].is_object());

        // The key a thread carries resolves to the id get_thread reads.
        let key = item_v2::thread_key(8863);
        let mut args = serde_json::Map::new();
        args.insert("item_ref".into(), Value::String(key));
        assert_eq!(resolve_hn_id(&args).unwrap(), 8863);

        // The handlers behind both names are real: they answer from their own argument checks,
        // not ToolNotFound.
        let get = connector
            .call_tool(CallToolRequestParam {
                name: "get_thread".into(),
                arguments: Some(serde_json::Map::new()),
            })
            .await;
        assert!(matches!(get, Err(ConnectorError::InvalidParams(_))));
        let mut bad_feed = serde_json::Map::new();
        bad_feed.insert("feed".into(), json!("nonsense"));
        bad_feed.insert("output_format".into(), json!("item_v2"));
        let list = connector
            .call_tool(CallToolRequestParam {
                name: "list_threads".into(),
                arguments: Some(bad_feed),
            })
            .await;
        assert!(matches!(list, Err(ConnectorError::InvalidParams(_))));
    }

    /// A2 and A3: two recordings of one thread, one reply apart, keep the key and change the hint.
    #[test]
    fn a_new_reply_changes_the_marker_and_keeps_the_key() {
        let before = item_v2::thread_item(100, &sample_thread());
        let after = item_v2::thread_item(100, &with_reply(sample_thread()));
        assert_eq!(before.key, "hackernews:item:100");
        assert_eq!(
            before.key, after.key,
            "A3: a reply must not change identity"
        );
        assert_ne!(
            before.marker, after.marker,
            "A2: a reply must change the hint"
        );
        assert_eq!(before.marker.as_deref(), Some("comments:3"));
        assert_eq!(after.marker.as_deref(), Some("comments:4"));
        assert_eq!(before.counts["comments"].as_i64(), Some(3));
        assert_eq!(after.counts["comments"].as_i64(), Some(4));
        before.check().unwrap();
        after.check().unwrap();

        // The listing entry of the same story gives the same hint as the whole thread.
        let entry = item_v2::story_entry(100, &with_reply(sample_thread()));
        assert_eq!(entry.key, after.key);
        assert_eq!(entry.marker, after.marker);
    }

    /// The count is a hint: an edited comment leaves it equal, and the body still differs.
    #[test]
    fn an_equal_marker_is_not_proof_the_text_is_unchanged() {
        let before = item_v2::thread_item(100, &sample_thread());
        let mut edited = sample_thread();
        edited.children.as_mut().unwrap()[0].text = Some("<p>First, edited</p>".into());
        let after = item_v2::thread_item(100, &edited);
        assert_eq!(before.marker, after.marker);
        assert_ne!(before.blocks, after.blocks);
        let described = serde_json::to_value(item_v2::description()).unwrap();
        assert!(described["kinds"][0]["change_types"]
            .as_array()
            .unwrap()
            .iter()
            .any(|c| c == "edited"));
    }

    #[test]
    fn an_unknown_date_stays_absent_and_a_stub_has_no_count() {
        let mut story = sample_thread();
        story.created_at = None;
        story.created_at_i = None;
        let item = item_v2::thread_item(100, &story);
        assert!(item.published_at.is_none());
        item.check().unwrap();
        let stub = item_v2::story_entry(7, &HackerNewsConnector::story_stub(7));
        assert!(stub.marker.is_none());
        assert!(stub.counts.get("comments").is_none());
    }

    fn response(page: i64, pages: i64, hits: i64) -> AlgoliaSearchResponse {
        let mut r: AlgoliaSearchResponse = serde_json::from_value(json!({})).unwrap();
        r.page = Some(page);
        r.nb_pages = Some(pages);
        r.nb_hits = Some(hits);
        r
    }

    #[test]
    fn search_pages_follow_the_page_rules() {
        let cursor = |next: i64| Some(format!("c{next}"));
        let more = item_v2::search_page(vec![], 20, &response(0, 3, 50), cursor);
        assert_eq!(more.stop_reason, StopReason::Continue);
        assert_eq!(more.next_cursor.as_deref(), Some("c1"));
        more.check().unwrap();

        let last = item_v2::search_page(vec![], 20, &response(2, 3, 50), cursor);
        assert_eq!(last.stop_reason, StopReason::Exhausted);
        assert!(last.next_cursor.is_none());
        last.check().unwrap();

        // Algolia serves 50 pages of 20 at most; more hits than that were cut off.
        let capped = item_v2::search_page(vec![], 20, &response(49, 50, 4000), cursor);
        assert_eq!(capped.stop_reason, StopReason::Limit);
        assert!(capped.next_cursor.is_none());
        capped.check().unwrap();

        let mut unknown = response(0, 1, 1);
        unknown.nb_pages = None;
        let unsure = item_v2::search_page(vec![], 20, &unknown, cursor);
        assert_eq!(unsure.stop_reason, StopReason::Limit);

        let mut no_cursor = item_v2::search_page(vec![], 20, &response(0, 3, 50), |_| None);
        assert_eq!(no_cursor.stop_reason, StopReason::Limit);
        no_cursor.next_cursor = None;
        no_cursor.check().unwrap();
    }

    fn status(code: u16, retry: Option<u64>) -> HnFetchError {
        HnFetchError::Status {
            status: code,
            retry_after_s: retry,
            body: String::new(),
        }
    }

    #[test]
    fn failures_are_classified_and_a_failed_page_is_valid() {
        let limited = status(429, Some(30)).to_get_error();
        assert_eq!(limited.class, GetErrorClass::RateLimited);
        assert_eq!(limited.retry_after_s, Some(30));
        assert_eq!(status(429, None).to_get_error().retry_after_s, None);
        assert_eq!(
            status(503, None).to_get_error().class,
            GetErrorClass::Transient
        );
        assert_eq!(
            HnFetchError::Transport("timed out".into())
                .to_get_error()
                .class,
            GetErrorClass::Transient
        );
        assert_eq!(
            status(403, None).to_get_error().class,
            GetErrorClass::Permanent
        );

        let page = item_v2::failed_page(vec![], &status(429, Some(7)));
        assert_eq!(page.stop_reason, StopReason::Error);
        assert!(page.next_cursor.is_none());
        assert_eq!(page.error.as_ref().unwrap().retry_after_s, Some(7));
        page.check().unwrap();
    }

    #[test]
    fn a_dead_story_is_gone_and_a_hiccup_is_not() {
        let key = "hackernews:item:9".to_string();
        let index_404 = status(404, None);

        let deleted =
            item_v2::absent_thread(9, &index_404, Ok(Some(json!({"id": 9, "deleted": true}))));
        assert_eq!(deleted.gone, vec![key.clone()]);
        let dead = item_v2::absent_thread(9, &index_404, Ok(Some(json!({"id": 9, "dead": true}))));
        assert_eq!(dead.gone, vec![key.clone()]);

        // The index lags a story that is alive: transient, never gone.
        let lag =
            item_v2::absent_thread(9, &index_404, Ok(Some(json!({"id": 9, "type": "story"}))));
        assert!(lag.gone.is_empty());
        assert_eq!(lag.failed[&key].class, GetErrorClass::Transient);

        // No record at all: permanent not_found, still not "gone".
        let never = item_v2::absent_thread(9, &index_404, Ok(None));
        assert!(never.gone.is_empty());
        assert_eq!(never.failed[&key].class, GetErrorClass::Permanent);
        assert_eq!(never.failed[&key].code.as_deref(), Some("not_found"));

        // The confirming read failed: the 404 stays ambiguous.
        let unconfirmed = item_v2::absent_thread(9, &index_404, Err(status(503, None)));
        assert!(unconfirmed.gone.is_empty());
        assert_eq!(unconfirmed.failed[&key].class, GetErrorClass::Transient);
        let throttled = item_v2::absent_thread(9, &index_404, Err(status(429, Some(12))));
        assert_eq!(throttled.failed[&key].class, GetErrorClass::RateLimited);
        assert_eq!(throttled.failed[&key].retry_after_s, Some(12));
        let refused = item_v2::absent_thread(9, &index_404, Err(status(403, None)));
        assert_eq!(refused.failed[&key].class, GetErrorClass::Transient);

        // A plain transient failure on the index is a failed key, not a gone one.
        let hiccup = item_v2::failed_thread(9, &status(502, None));
        assert!(hiccup.gone.is_empty());
        assert_eq!(hiccup.failed[&key].class, GetErrorClass::Transient);

        // The answers read back through the shared get parser.
        let value = serde_json::to_value(&deleted).unwrap();
        let batch = crate::item::get_answer_from_value(value).unwrap();
        assert_eq!(batch.gone, vec![key]);
    }
}
