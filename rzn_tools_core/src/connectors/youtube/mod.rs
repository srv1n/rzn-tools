// src/connectors/youtube/mod.rs

use crate::error::ConnectorError;
use crate::http::Egress;
use crate::item::{GetError, GetErrorClass};
mod item_v2;
mod yt_dlp;

use crate::ingest::{self, OutputFormat};
use crate::utils::{clean_html_entities, structured_result, structured_result_with_text};
#[cfg(feature = "browser-cookie-import")]
use crate::utils::{get_cookies, match_browser};
use crate::{auth::AuthDetails, Connector, URLParamExtraction, URLPatternSpec};
use async_trait::async_trait;
use chrono::TimeZone;
use chrono::{DateTime, Duration, NaiveDate, Utc};
use once_cell::sync::Lazy;
use regex::Regex;
use reqwest::header::{HeaderMap, HeaderValue, COOKIE};
use reqwest::Client as HttpClient;
use rmcp::model::*;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::borrow::Cow;
use std::cmp::Ordering;
use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering as AtomicOrdering};
use std::sync::Arc;
use std::time::Duration as StdDuration;
use url::{form_urlencoded, Url};

fn inline_output_format_property(schema: &mut Value) {
    let schema_obj = schema
        .as_object_mut()
        .expect("Input schema must be a JSON object");
    let properties = schema_obj
        .get_mut("properties")
        .and_then(|v| v.as_object_mut())
        .expect("Input schema must have properties");
    properties.insert(
        "output_format".to_string(),
        ingest::output_format_property(),
    );

    if let Some(required) = schema_obj
        .get_mut("required")
        .and_then(|v| v.as_array_mut())
    {
        required.retain(|v| v.as_str() != Some("output_format"));
    }
}

// Input/Output structs for tools
/// Response format for controlling output verbosity
#[derive(Debug, Serialize, Deserialize, JsonSchema, Clone, Copy, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum ResponseFormat {
    /// Minimal response for token efficiency - only essential fields (default)
    #[default]
    Concise,
    /// Full response with all metadata
    Detailed,
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct GetVideoDetailsInput {
    /// Scheduled channel detail: use only the configured exit, and supply a
    /// marked description when the playable video has no caption tracks.
    #[serde(default)]
    pub channel_video: bool,
    /// YouTube video ID/URL, playlist ID/URL, or channel handle/URL.
    #[serde(default)]
    pub video_id: Option<String>,
    /// Normalized item_ref (e.g., youtube:video:dQw4w9WgXcQ, youtube:playlist:PL..., youtube:channel:UC...)
    #[serde(default)]
    pub item_ref: Option<String>,
    /// Canonical URL for the video, playlist, or channel
    #[serde(default)]
    pub url: Option<String>,
    /// Response verbosity: 'concise' returns only title and transcript/chapters, 'detailed' includes description and all metadata
    #[serde(default)]
    pub response_format: ResponseFormat,
    /// Output format: 'raw' (default), 'item_v2' for ingestion, or 'display_v1'
    #[serde(default)]
    pub output_format: OutputFormat,
    /// Optional hard cap on outgoing HTTP requests for this call (including redirects and retries).
    /// When set, the call stops cleanly before exceeding the cap and disables the yt-dlp fallback.
    #[serde(default)]
    pub max_requests: Option<u32>,
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct SearchVideosInput {
    /// Search query string
    pub query: String,
    /// Maximum number of results to return
    #[serde(default = "default_limit")]
    #[schemars(default = "default_limit")]
    pub limit: u64,
    /// Type of content to search for
    #[serde(default = "default_search_category")]
    #[schemars(default = "default_search_category")]
    pub search_type: SearchCategory,
    /// Sort order for results
    #[serde(default)]
    pub sort: Option<SearchSort>,
    /// Filter by upload date
    #[serde(default)]
    pub upload_date: Option<UploadDateFilter>,
    /// Response verbosity: 'concise' returns only id/title/url, 'detailed' includes all metadata
    #[serde(default)]
    pub response_format: ResponseFormat,
    /// Output format: 'raw' (default), 'item_v2' for ingestion, or 'display_v1'
    #[serde(default)]
    pub output_format: OutputFormat,
}

fn default_limit() -> u64 {
    5
}

#[derive(Debug, Serialize, Deserialize, JsonSchema, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ListSource {
    Channel,
    Playlist,
}

fn default_list_source() -> ListSource {
    ListSource::Channel
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct ListVideosInput {
    /// What you are listing: a channel's uploads or a playlist's items.
    #[serde(default = "default_list_source")]
    #[schemars(default = "default_list_source")]
    pub source: ListSource,

    /// Channel identifier. Accepts a channel ID (UC...), a channel URL, or a handle like "@hubermanlab".
    #[serde(default)]
    pub channel: Option<String>,

    /// Playlist identifier. Accepts a playlist ID (PL.../UU...) or a playlist URL.
    #[serde(default)]
    pub playlist: Option<String>,

    /// Cap on the total number of videos across all pages of the walk. A walk the cap cuts short
    /// ends with stop_reason `limit` (partial). Omit it to list everything.
    #[serde(default)]
    pub limit: Option<u64>,

    /// Videos per call. Not a cap: a page that is full returns `next_cursor`, and the walk goes on
    /// until stop_reason is `exhausted`. Omit it to get the whole listing in one call.
    #[serde(default)]
    pub page_size: Option<u64>,

    /// `next_cursor` from the previous page of the same channel or playlist.
    #[serde(default)]
    pub cursor: Option<String>,

    /// Optional RFC3339 timestamp; only include videos published at/after this time.
    #[serde(default)]
    pub published_after: Option<String>,

    /// Optional relative filter; only include videos published in the last N days (UTC, relative to now).
    /// If provided, this overrides published_after.
    #[serde(default)]
    pub published_within_days: Option<u32>,

    /// Output format: 'raw' (default), 'item_v2' for ingestion, or 'display_v1'
    #[serde(default)]
    pub output_format: OutputFormat,
    /// Optional hard cap on outgoing HTTP requests for this call (including redirects and retries).
    /// When set, the call stops cleanly before exceeding the cap and disables the yt-dlp fallback.
    #[serde(default)]
    pub max_requests: Option<u32>,
}

#[derive(Debug, Serialize, Deserialize, JsonSchema, Clone)]
pub struct ListedVideo {
    /// 1-based position in the returned channel/playlist ordering.
    pub index: u64,
    pub id: String,
    pub title: String,
    pub url: String,
    pub published_at: Option<String>,
    /// YouTube's own wording when it gave only a relative time ("2 weeks ago"). `published_at`
    /// is then an estimate from the time of the call, not a publication time.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub published_label: Option<String>,
    /// UI-friendly channel name. Kept alongside `channel_title` for downstream ergonomics.
    pub channel: Option<String>,
    pub channel_title: Option<String>,
    pub channel_id: Option<String>,
    pub playlist_id: Option<String>,
    pub playlist_title: Option<String>,
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct ListVideosOutput {
    /// Ordered videos. This is the canonical enumeration field for downstream scripts.
    pub entries: Vec<ListedVideo>,
    pub source: ListSource,
    pub channel_id: Option<String>,
    pub channel_title: Option<String>,
    pub playlist_id: Option<String>,
    pub playlist_title: Option<String>,
    /// `continue` (call again with `next_cursor`), `exhausted` (the listing ended) or `limit`
    /// (the cap or the connector's page bound cut it short).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stop_reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<String>,
    /// True when `max_requests` was set and the call stopped at the limit.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_limit_reached: Option<bool>,
    /// Outgoing HTTP requests sent by this call, reported when `max_requests` was set.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub requests_used: Option<u32>,
}

fn default_resolve_limit() -> u64 {
    5
}

fn default_prefer_verified() -> bool {
    true
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct ResolveChannelInput {
    /// Free-text channel query (e.g., "Andrew Huberman"). Returns candidate channels.
    #[serde(default)]
    pub query: Option<String>,

    /// Explicit channel identifier to normalize to a channel ID (UC...) when possible.
    /// Accepts a channel ID, channel URL, or handle like "@hubermanlab".
    #[serde(default)]
    pub channel: Option<String>,

    /// Max candidates to return (default: 5).
    #[serde(default = "default_resolve_limit")]
    #[schemars(default = "default_resolve_limit")]
    pub limit: u64,

    /// Prefer verified channels when ranking candidates (default: true).
    #[serde(default = "default_prefer_verified")]
    #[schemars(default = "default_prefer_verified")]
    pub prefer_verified: bool,
}

#[derive(Debug, Serialize, Deserialize, JsonSchema, Clone)]
pub struct ChannelCandidate {
    pub channel_id: String,
    pub title: String,
    pub url: String,
    pub verified: bool,
    pub subscribers: u64,
    pub score: f64,
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct ResolveChannelOutput {
    /// Heuristic best guess (may be None if no candidates found).
    pub recommended: Option<ChannelCandidate>,
    /// Ranked candidates (best first).
    pub candidates: Vec<ChannelCandidate>,
    /// When `channel` was provided, this is the normalized UC... ID if resolved.
    pub resolved_channel_id: Option<String>,
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct SearchVideosOutput {
    pub results: Vec<SearchResultItem>,
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct VideoSearchResult {
    pub id: String,
    pub title: String,
    pub description: String,
    pub thumbnail: String,
    pub url: String,
    pub duration_seconds: u64,
    pub views: u64,
    pub uploaded_at: Option<String>,
    pub channel_name: String,
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct PlaylistSearchResult {
    pub id: String,
    pub title: String,
    pub url: String,
    pub thumbnail: String,
    pub channel: ChannelSearchResult,
    pub video_count: u64,
    pub views: u64,
    pub last_update: Option<String>,
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct ChannelSearchResult {
    pub id: String,
    pub title: String,
    pub url: String,
    pub thumbnail: String,
    pub verified: bool,
    pub subscribers: u64,
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "type", content = "data", rename_all = "snake_case")]
pub enum SearchResultItem {
    Video(VideoSearchResult),
    Playlist(PlaylistSearchResult),
    Channel(ChannelSearchResult),
}

#[derive(Debug, Serialize, Deserialize, JsonSchema, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum SearchCategory {
    Video,
    Playlist,
    Channel,
    All,
}

fn default_search_category() -> SearchCategory {
    SearchCategory::Video
}

#[derive(Debug, Serialize, Deserialize, JsonSchema, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum SearchSort {
    Relevance,
    ViewsDesc,
    ViewsAsc,
    DurationDesc,
    DurationAsc,
    SubscribersDesc,
    SubscribersAsc,
    PlaylistVideosDesc,
    PlaylistVideosAsc,
}

#[derive(Debug, Serialize, Deserialize, JsonSchema, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum UploadDateFilter {
    Any,
    LastHour,
    Today,
    ThisWeek,
    ThisMonth,
    ThisYear,
}

fn apply_sort(
    results: &mut [SearchResultItem],
    sort: Option<SearchSort>,
    category: SearchCategory,
) -> Result<(), ConnectorError> {
    let Some(sort) = sort else {
        return Ok(());
    };

    if sort == SearchSort::Relevance {
        return Ok(());
    }

    match category {
        SearchCategory::Video => sort_videos(results, sort),
        SearchCategory::Playlist => sort_playlists(results, sort),
        SearchCategory::Channel => sort_channels(results, sort),
        SearchCategory::All => Err(ConnectorError::InvalidParams(
            "Sorting is only supported when search_type is video, playlist, or channel".to_string(),
        )),
    }
}

fn sort_videos(results: &mut [SearchResultItem], sort: SearchSort) -> Result<(), ConnectorError> {
    use SearchSort::*;

    match sort {
        ViewsDesc => {
            results.sort_by(|a, b| match (a, b) {
                (SearchResultItem::Video(a), SearchResultItem::Video(b)) => b.views.cmp(&a.views),
                _ => Ordering::Equal,
            });
            Ok(())
        }
        ViewsAsc => {
            results.sort_by(|a, b| match (a, b) {
                (SearchResultItem::Video(a), SearchResultItem::Video(b)) => a.views.cmp(&b.views),
                _ => Ordering::Equal,
            });
            Ok(())
        }
        DurationDesc => {
            results.sort_by(|a, b| match (a, b) {
                (SearchResultItem::Video(a), SearchResultItem::Video(b)) => {
                    b.duration_seconds.cmp(&a.duration_seconds)
                }
                _ => Ordering::Equal,
            });
            Ok(())
        }
        DurationAsc => {
            results.sort_by(|a, b| match (a, b) {
                (SearchResultItem::Video(a), SearchResultItem::Video(b)) => {
                    a.duration_seconds.cmp(&b.duration_seconds)
                }
                _ => Ordering::Equal,
            });
            Ok(())
        }
        SubscribersDesc | SubscribersAsc | PlaylistVideosDesc | PlaylistVideosAsc | Relevance => {
            Err(ConnectorError::InvalidParams(format!(
                "Sort {:?} is not supported for video search",
                sort
            )))
        }
    }
}

fn sort_playlists(
    results: &mut [SearchResultItem],
    sort: SearchSort,
) -> Result<(), ConnectorError> {
    use SearchSort::*;

    match sort {
        ViewsDesc => {
            results.sort_by(|a, b| match (a, b) {
                (SearchResultItem::Playlist(a), SearchResultItem::Playlist(b)) => {
                    b.views.cmp(&a.views)
                }
                _ => Ordering::Equal,
            });
            Ok(())
        }
        ViewsAsc => {
            results.sort_by(|a, b| match (a, b) {
                (SearchResultItem::Playlist(a), SearchResultItem::Playlist(b)) => {
                    a.views.cmp(&b.views)
                }
                _ => Ordering::Equal,
            });
            Ok(())
        }
        PlaylistVideosDesc => {
            results.sort_by(|a, b| match (a, b) {
                (SearchResultItem::Playlist(a), SearchResultItem::Playlist(b)) => {
                    b.video_count.cmp(&a.video_count)
                }
                _ => Ordering::Equal,
            });
            Ok(())
        }
        PlaylistVideosAsc => {
            results.sort_by(|a, b| match (a, b) {
                (SearchResultItem::Playlist(a), SearchResultItem::Playlist(b)) => {
                    a.video_count.cmp(&b.video_count)
                }
                _ => Ordering::Equal,
            });
            Ok(())
        }
        DurationDesc | DurationAsc | SubscribersDesc | SubscribersAsc | Relevance => {
            Err(ConnectorError::InvalidParams(format!(
                "Sort {:?} is not supported for playlist search",
                sort
            )))
        }
    }
}

fn sort_channels(results: &mut [SearchResultItem], sort: SearchSort) -> Result<(), ConnectorError> {
    use SearchSort::*;

    match sort {
        SubscribersDesc => {
            results.sort_by(|a, b| match (a, b) {
                (SearchResultItem::Channel(a), SearchResultItem::Channel(b)) => {
                    b.subscribers.cmp(&a.subscribers)
                }
                _ => Ordering::Equal,
            });
            Ok(())
        }
        SubscribersAsc => {
            results.sort_by(|a, b| match (a, b) {
                (SearchResultItem::Channel(a), SearchResultItem::Channel(b)) => {
                    a.subscribers.cmp(&b.subscribers)
                }
                _ => Ordering::Equal,
            });
            Ok(())
        }
        ViewsDesc | ViewsAsc | DurationDesc | DurationAsc | PlaylistVideosDesc
        | PlaylistVideosAsc | Relevance => Err(ConnectorError::InvalidParams(format!(
            "Sort {:?} is not supported for channel search",
            sort
        ))),
    }
}

fn apply_upload_date_filter(
    results: &mut Vec<SearchResultItem>,
    filter: Option<UploadDateFilter>,
    category: SearchCategory,
) -> Result<(), ConnectorError> {
    let Some(filter) = filter else {
        return Ok(());
    };

    if filter == UploadDateFilter::Any {
        return Ok(());
    }

    if category == SearchCategory::Channel {
        return Err(ConnectorError::InvalidParams(
            "upload_date filter is not supported for channel search".to_string(),
        ));
    }

    let Some(cutoff) = cutoff_for_filter(filter) else {
        return Ok(());
    };

    results.retain(|item| match item {
        SearchResultItem::Video(video) => video
            .uploaded_at
            .as_deref()
            .and_then(parse_uploaded_timestamp)
            .map(|timestamp| timestamp >= cutoff)
            .unwrap_or(false),
        SearchResultItem::Playlist(playlist) => playlist
            .last_update
            .as_deref()
            .and_then(parse_uploaded_timestamp)
            .map(|timestamp| timestamp >= cutoff)
            .unwrap_or(false),
        SearchResultItem::Channel(_) => false,
    });

    Ok(())
}

fn cutoff_for_filter(filter: UploadDateFilter) -> Option<DateTime<Utc>> {
    let now = Utc::now();

    match filter {
        UploadDateFilter::Any => None,
        UploadDateFilter::LastHour => Some(now - Duration::hours(1)),
        UploadDateFilter::Today => {
            let midnight = now.date_naive().and_hms_opt(0, 0, 0)?;
            Some(Utc.from_utc_datetime(&midnight))
        }
        UploadDateFilter::ThisWeek => Some(now - Duration::days(7)),
        UploadDateFilter::ThisMonth => Some(now - Duration::days(30)),
        UploadDateFilter::ThisYear => Some(now - Duration::days(365)),
    }
}

/// "3 weeks ago", "Streamed 2 days ago": a label, not a time.
pub(super) fn is_relative_time(raw: &str) -> bool {
    static RELATIVE: Lazy<Regex> = Lazy::new(|| {
        Regex::new(r"(?i)\d+\s+(second|minute|hour|day|week|month|year)s?\s+ago").unwrap()
    });
    RELATIVE.is_match(raw)
}

fn parse_uploaded_timestamp(raw: &str) -> Option<DateTime<Utc>> {
    let cleaned = raw.trim();
    if cleaned.is_empty() {
        return None;
    }

    let base = cleaned.split('•').next().unwrap_or(cleaned).trim();
    if base.eq_ignore_ascii_case("live") {
        return None;
    }

    let mut normalized = base;

    static PREFIXES: [&str; 8] = [
        "Streamed live on ",
        "Streamed live ",
        "Streamed ",
        "Premiered ",
        "Uploaded ",
        "Live streamed on ",
        "Last updated on ",
        "Last update on ",
    ];

    loop {
        let mut stripped = None;
        for prefix in PREFIXES {
            if normalized.len() >= prefix.len()
                && normalized[..prefix.len()].eq_ignore_ascii_case(prefix)
            {
                stripped = Some(normalized[prefix.len()..].trim());
                break;
            }
        }

        if let Some(rest) = stripped {
            normalized = rest;
        } else {
            break;
        }
    }

    // Handle relative expressions like "3 years ago"
    static RELATIVE_RE: Lazy<Regex> = Lazy::new(|| {
        Regex::new(r"(?i)(?P<num>\d+)\s+(?P<unit>second|minute|hour|day|week|month|year)s?\s+ago")
            .unwrap()
    });

    if let Some(caps) = RELATIVE_RE.captures(normalized) {
        let num = caps.name("num")?.as_str().parse::<i64>().ok()?;
        let unit = caps.name("unit")?.as_str().to_lowercase();
        let duration = match unit.as_str() {
            "second" => Duration::seconds(num),
            "minute" => Duration::minutes(num),
            "hour" => Duration::hours(num),
            "day" => Duration::days(num),
            "week" => Duration::weeks(num),
            "month" => Duration::days(num * 30),
            "year" => Duration::days(num * 365),
            _ => return None,
        };
        return Some(Utc::now() - duration);
    }

    // Handle absolute dates like "Jan 1, 2023"
    static DATE_FORMATS: Lazy<Vec<&'static str>> = Lazy::new(|| {
        vec![
            "%b %e, %Y",
            "%b %d, %Y",
            "%B %e, %Y",
            "%B %d, %Y",
            "%b %Y",
            "%B %Y",
            "%Y",
        ]
    });

    for format in DATE_FORMATS.iter() {
        if let Ok(date) = NaiveDate::parse_from_str(normalized, format) {
            let midnight = date.and_hms_opt(0, 0, 0)?;
            return Some(Utc.from_utc_datetime(&midnight));
        }
    }

    None
}

#[derive(Debug, Serialize, Deserialize, JsonSchema, Clone)]
pub struct YouTubeContent {
    pub id: String,
    pub title: String,
    pub description: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub transcript: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub chapters: Vec<ChapterContent>,
    /// When `transcript` is None and `chapters` is empty, this gives the
    /// agent a short machine-readable reason (e.g. "transcripts_disabled",
    /// "no_english_transcript", "age_restricted", "video_unavailable",
    /// "ip_blocked", "bot_check"). Absent when a transcript was successfully fetched.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub transcript_unavailable_reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_limit_reached: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub requests_used: Option<u32>,
}

/// Concise version of YouTubeContent for token efficiency
#[derive(Debug, Serialize, Deserialize, JsonSchema, Clone)]
pub struct YouTubeContentConcise {
    pub title: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub transcript: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub chapters: Vec<ChapterContentConcise>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub transcript_unavailable_reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_limit_reached: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub requests_used: Option<u32>,
}

/// Concise chapter content - just heading and content
#[derive(Debug, Serialize, Deserialize, Clone, JsonSchema)]
pub struct ChapterContentConcise {
    pub heading: String,
    pub content: String,
}

#[derive(Debug, Deserialize)]
struct TimedTextTrack {
    #[serde(rename = "baseUrl")]
    base_url: Option<String>,
    #[serde(rename = "languageCode")]
    language_code: Option<String>,
    kind: Option<String>,
}

#[derive(Debug, Clone)]
struct TimedTextTranscript {
    text: String,
    language_code: String,
    is_generated: bool,
    segments: Vec<TimedTextSegment>,
}

#[derive(Debug, Clone)]
struct TimedTextSegment {
    text: String,
    start_ms: u64,
    duration_ms: u64,
}

#[derive(Debug, Clone)]
struct YouTubeVideoDetails {
    title: String,
    description: String,
    channel_id: String,
    channel_name: String,
    publish_date: Option<String>,
    upload_date: Option<String>,
    duration_seconds: u64,
    view_count: u64,
    keywords: Vec<String>,
    is_live_content: bool,
    chapters: Vec<VideoChapter>,
}

#[derive(Debug, Clone)]
struct VideoChapter {
    title: String,
    start_time: i32,
}

/// Concise video search result - includes key metadata for LLM decision-making
#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct VideoSearchResultConcise {
    pub id: String,
    pub title: String,
    pub url: String,
    pub channel_name: String,
    pub views: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub uploaded_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub snippet: Option<String>,
}

/// Concise playlist search result
#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct PlaylistSearchResultConcise {
    pub id: String,
    pub title: String,
    pub url: String,
}

/// Concise channel search result
#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct ChannelSearchResultConcise {
    pub id: String,
    pub title: String,
    pub url: String,
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "type", content = "data", rename_all = "snake_case")]
pub enum SearchResultItemConcise {
    Video(VideoSearchResultConcise),
    Playlist(PlaylistSearchResultConcise),
    Channel(ChannelSearchResultConcise),
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct SearchVideosOutputConcise {
    pub results: Vec<SearchResultItemConcise>,
}

#[derive(Debug, Serialize, Deserialize, Clone, JsonSchema)]
pub struct ChapterContent {
    pub heading: String,
    pub start_time: i32,
    pub content: String,
}

#[derive(Clone)]
pub struct YouTubeConnector {
    cookie_header: Option<String>,
    egress: Egress,
    origin: String,
}

// The broker retries a per-key "blocked:" answer with the fallback profile
// installed as proxy_url. Never make a direct request to trigger that retry.
fn channel_proxy_block(
    egress: &Egress,
    channel_video: bool,
    video_id: &str,
) -> Option<crate::item::ItemsBatch> {
    (channel_video && egress.proxy_url().is_none()).then(|| {
        item_v2::unplayable_answer(
            video_id,
            "ip_blocked",
            "blocked: channel_video requires a proxy connection",
        )
    })
}

impl YouTubeConnector {
    pub async fn new(auth: Option<AuthDetails>) -> Result<Self, ConnectorError> {
        let mut connector = YouTubeConnector {
            cookie_header: None,
            egress: Egress::default(),
            origin: YOUTUBE_ORIGIN.to_string(),
        };

        if let Some(auth) = auth {
            connector.set_auth_details(auth).await?;
        }

        Ok(connector)
    }

    #[cfg(test)]
    fn with_origin(mut self, origin: impl Into<String>) -> Self {
        self.origin = origin.into();
        self
    }
}

#[async_trait]
impl Connector for YouTubeConnector {
    fn name(&self) -> &'static str {
        "youtube"
    }

    fn description(&self) -> &'static str {
        "YouTube video retrieval, transcript extraction, channel resolution, and feed search."
    }

    fn display_name(&self) -> &'static str {
        "YouTube"
    }

    fn icon(&self) -> &'static str {
        "youtube"
    }

    fn categories(&self) -> Vec<&'static str> {
        vec!["video", "media", "social"]
    }

    fn requires_auth(&self) -> bool {
        false
    }

    fn url_patterns(&self) -> Vec<URLPatternSpec> {
        vec![
            URLPatternSpec {
                pattern:
                    r"(?:https?://)?(?:www\.)?youtube\.com/playlist\?(?:[^#\s]*?&)?list=([A-Za-z0-9_-]+)"
                        .to_string(),
                default_tool: "list".to_string(),
                description: "List playlist videos".to_string(),
                param_extraction: vec![URLParamExtraction {
                    capture_group: 1,
                    param_name: "playlist".to_string(),
                    use_full_url: false,
                }],
            },
            URLPatternSpec {
                pattern:
                    r"(?:https?://)?(?:www\.)?(?:youtube\.com/watch\?v=|youtu\.be/)([A-Za-z0-9_-]+)"
                        .to_string(),
                default_tool: "get".to_string(),
                description: "Get video details and transcript".to_string(),
                param_extraction: vec![URLParamExtraction {
                    capture_group: 1,
                    param_name: "video_id".to_string(),
                    use_full_url: false,
                }],
            },
            URLPatternSpec {
                pattern:
                    r"(?:https?://)?(?:www\.)?youtube\.com/(@[A-Za-z0-9_.-]+)(?:/(?:videos|streams|shorts|featured))?"
                        .to_string(),
                default_tool: "list".to_string(),
                description: "List channel uploads by handle".to_string(),
                param_extraction: vec![URLParamExtraction {
                    capture_group: 1,
                    param_name: "channel".to_string(),
                    use_full_url: false,
                }],
            },
            URLPatternSpec {
                pattern: r"(?:https?://)?(?:www\.)?youtube\.com/channel/([A-Za-z0-9_-]+)"
                    .to_string(),
                default_tool: "list".to_string(),
                description: "List channel uploads by ID".to_string(),
                param_extraction: vec![URLParamExtraction {
                    capture_group: 1,
                    param_name: "channel".to_string(),
                    use_full_url: false,
                }],
            },
        ]
    }

    async fn set_auth_details(&mut self, details: AuthDetails) -> Result<(), ConnectorError> {
        self.egress = Egress::from_auth(&details)?;
        if let Some(cookie_header) = details.get("cookie").or_else(|| details.get("cookies")) {
            self.cookie_header = Some(cookie_header.to_string());
            return Ok(());
        }

        if let Some(browser) = details.get("browser") {
            #[cfg(feature = "browser-cookie-import")]
            {
                let browser = match_browser(browser.to_string())
                    .await
                    .map_err(|e| ConnectorError::Other(e.to_string()))?;
                let cookies = get_cookies(browser, "youtube.com".to_string())
                    .await
                    .map_err(|e| ConnectorError::Other(e.to_string()))?;

                self.cookie_header = Some(cookies);
                return Ok(());
            }

            #[cfg(not(feature = "browser-cookie-import"))]
            {
                return Err(ConnectorError::InvalidInput(format!(
                    "Automatic browser cookie import for '{browser}' requires the browser-cookie-import feature; supply a raw cookie header or use rzn-browser instead"
                )));
            }
        }

        Ok(()) // No auth
    }

    async fn list_tools(
        &self,
        _request: Option<PaginatedRequestParam>,
    ) -> Result<ListToolsResult, ConnectorError> {
        let mut get_schema = serde_json::to_value(schemars::schema_for!(GetVideoDetailsInput))
            .map_err(|e| ConnectorError::Other(e.to_string()))?;
        inline_output_format_property(&mut get_schema);
        if let Some(obj) = get_schema.as_object_mut() {
            obj.insert(
                "examples".to_string(),
                json!([
                    {
                        "description": "Get details by video ID",
                        "input": { "video_id": "dQw4w9WgXcQ", "response_format": "concise" }
                    },
                    {
                        "description": "Get details by URL",
                        "input": {
                            "url": "https://www.youtube.com/watch?v=dQw4w9WgXcQ",
                            "response_format": "concise",
                            "output_format": "item_v2"
                        }
                    },
                    {
                        "description": "Get details by item_ref",
                        "input": { "item_ref": "youtube:video:dQw4w9WgXcQ" }
                    },
                    {
                        "description": "Enumerate a playlist with get",
                        "input": {
                            "url": "https://www.youtube.com/playlist?list=PL590L5WQmH8fJ54F9CrK3KrhE6i2yWm9n"
                        }
                    },
                    {
                        "description": "Enumerate channel uploads with get",
                        "input": { "video_id": "@hubermanlab" }
                    }
                ]),
            );
            obj.insert(
                "_meta".to_string(),
                json!({
                    "category": "read",
                    "tags": ["video", "media", "social"],
                    "auth_required": false,
                    "supports_output_format": true,
                    "supports_cursor": false
                }),
            );
        }

        let mut search_schema = serde_json::to_value(schemars::schema_for!(SearchVideosInput))
            .map_err(|e| ConnectorError::Other(e.to_string()))?;
        inline_output_format_property(&mut search_schema);
        if let Some(obj) = search_schema.as_object_mut() {
            obj.insert(
                "examples".to_string(),
                json!([
                    {
                        "description": "Search videos by keyword",
                        "input": {
                            "query": "rust async",
                            "limit": 5,
                            "search_type": "video",
                            "output_format": "item_v2"
                        }
                    },
                    {
                        "description": "Search channels",
                        "input": { "query": "Andrew Huberman", "search_type": "channel", "limit": 5 }
                    }
                ]),
            );
            obj.insert(
                "_meta".to_string(),
                json!({
                    "category": "search",
                    "tags": ["video", "media", "social"],
                    "auth_required": false,
                    "supports_output_format": true,
                    "supports_cursor": false
                }),
            );
        }

        let mut list_schema = serde_json::to_value(schemars::schema_for!(ListVideosInput))
            .map_err(|e| ConnectorError::Other(e.to_string()))?;
        inline_output_format_property(&mut list_schema);
        if let Some(obj) = list_schema.as_object_mut() {
            obj.insert(
                "examples".to_string(),
                json!([
                    {
                        "description": "List all channel uploads, stopping after 30 days",
                        "input": {
                            "source": "channel",
                            "channel": "@hubermanlab",
                            "published_within_days": 30,
                            "output_format": "item_v2"
                        }
                    },
                    {
                        "description": "Walk a playlist 25 videos at a time; repeat with the returned next_cursor until stop_reason is exhausted",
                        "input": {
                            "source": "playlist",
                            "playlist": "PL590L5WQmH8fJ54F9CrK3KrhE6i2yWm9n",
                            "page_size": 25,
                            "output_format": "item_v2"
                        }
                    }
                ]),
            );
            obj.insert(
                "_meta".to_string(),
                json!({
                    "category": "list",
                    "tags": ["video", "media", "social"],
                    "auth_required": false,
                    "supports_output_format": true,
                    "supports_cursor": true
                }),
            );
        }

        let mut resolve_schema = serde_json::to_value(schemars::schema_for!(ResolveChannelInput))
            .map_err(|e| ConnectorError::Other(e.to_string()))?;
        if let Some(obj) = resolve_schema.as_object_mut() {
            obj.insert(
                "examples".to_string(),
                json!([
                    {
                        "description": "Resolve by handle",
                        "input": { "channel": "@openai" }
                    },
                    {
                        "description": "Resolve by query",
                        "input": { "query": "OpenAI", "limit": 5, "prefer_verified": true }
                    }
                ]),
            );
            obj.insert(
                "_meta".to_string(),
                json!({
                    "category": "resolve",
                    "tags": ["video", "media", "social"],
                    "auth_required": false,
                    "supports_output_format": false,
                    "supports_cursor": false
                }),
            );
        }

        let tools = vec![
            Tool {
                name: Cow::Borrowed("get"),
                title: Some("Get Video Or Enumerate Playlist/Channel".into()),
                description: Some(Cow::Borrowed(
                    "Default YouTube retrieval tool. Use this for a known video when you want transcript, chapters, and core metadata; playlist IDs/URLs and channel handles/URLs enumerate ordered `entries`. Accepts `url`, `video_id`, or `item_ref`. For agent use, prefer `response_format=\"concise\"` for videos and `output_format=\"item_v2\"` for ingestion. Key args: exactly one of url/video_id/item_ref, plus optional response_format and output_format.",
                )),
                input_schema: Arc::new(
                    get_schema
                        .as_object()
                        .expect("Schema object")
                        .clone(),
                ),
                output_schema: None,
                annotations: Some(ToolAnnotations::new().read_only(true).open_world(true)),
                icons: None,
            },
            Tool {
                name: Cow::Borrowed("search"),
                title: Some("Search Videos".into()),
                description: Some(Cow::Borrowed(
                    "Search YouTube when you do not already know the target video, playlist, or channel. Default to `search_type=\"video\"`; pass the returned `url` or `item_ref` into `get` for transcript retrieval. Key args: query (required), optional search_type, limit, response_format, output_format.",
                )),
                input_schema: Arc::new(
                    search_schema
                        .as_object()
                        .expect("Schema object")
                        .clone(),
                ),
                output_schema: None,
                annotations: Some(ToolAnnotations::new().read_only(true).open_world(true)),
                icons: None,
            },
            Tool {
                name: Cow::Borrowed("list"),
                title: Some("List Channel Or Playlist Videos".into()),
                description: Some(Cow::Borrowed(
                    "List channel uploads or playlist videos from YouTube's own pages. With no `page_size` one call walks the whole listing. With `page_size` each call returns that many videos and a `next_cursor`; pass it back as `cursor` until `stop_reason` is `exhausted`. `limit` caps the total across pages and ends the walk with stop_reason `limit` (partial). Any other stop_reason (`error`, `challenge`) is also partial. Key args: channel or playlist, optional page_size, cursor, limit, published_after or published_within_days, output_format.",
                )),
                input_schema: Arc::new(
                    list_schema
                        .as_object()
                        .expect("Schema object")
                        .clone(),
                ),
                output_schema: None,
                annotations: Some(ToolAnnotations::new().read_only(true).open_world(true)),
                icons: None,
            },
            Tool {
                name: Cow::Borrowed("resolve_channel"),
                title: Some("Resolve Channel".into()),
                description: Some(Cow::Borrowed(
                    "Resolve a handle, URL, or channel-name query to a stable UC... channel id. Use this only when you specifically need channel identity normalization; do not call it before `get` for normal video transcript retrieval. Key args: channel or query, optional limit and prefer_verified.",
                )),
                input_schema: Arc::new(
                    resolve_schema
                        .as_object()
                        .expect("Schema object")
                        .clone(),
                ),
                output_schema: None,
                annotations: Some(ToolAnnotations::new().read_only(true).open_world(true)),
                icons: None,
            },
            Tool {
                name: Cow::Borrowed("describe"),
                title: Some("Describe For Ingestion".into()),
                description: Some(Cow::Borrowed(
                    "What this connector gives an index: per item kind, the identity rule, the listing type, the scopes the list tool takes, and every field. Takes no arguments. Returns rzn.describe/v2.",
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
        let args_map = serde_json::Map::from_iter(args);

        match name {
            "describe" => structured_result(&item_v2::description()),
            "get" => {
                let input: GetVideoDetailsInput =
                    serde_json::from_value(Value::Object(args_map))
                        .map_err(|e| ConnectorError::InvalidParams(e.to_string()))?;

                let target = resolve_get_target(&input)?;
                if input.channel_video
                    && (!matches!(&target, YouTubeGetTarget::Video(_))
                        || input.output_format != OutputFormat::ItemV2)
                {
                    return Err(ConnectorError::InvalidParams(
                        "channel_video requires a video and output_format=item_v2".into(),
                    ));
                }
                let video_id = match target {
                    YouTubeGetTarget::Video(video_id) => video_id,
                    YouTubeGetTarget::Playlist(playlist) => {
                        return list_videos_call_result(
                            &self.egress,
                            &self.origin,
                            ListVideosInput {
                                source: ListSource::Playlist,
                                channel: None,
                                playlist: Some(playlist),
                                limit: None,
                                page_size: None,
                                cursor: None,
                                published_after: None,
                                published_within_days: None,
                                output_format: input.output_format,
                                max_requests: input.max_requests,
                            },
                        )
                        .await;
                    }
                    YouTubeGetTarget::Channel(channel) => {
                        return list_videos_call_result(
                            &self.egress,
                            &self.origin,
                            ListVideosInput {
                                source: ListSource::Channel,
                                channel: Some(channel),
                                playlist: None,
                                limit: None,
                                page_size: None,
                                cursor: None,
                                published_after: None,
                                published_within_days: None,
                                output_format: input.output_format,
                                max_requests: input.max_requests,
                            },
                        )
                        .await;
                    }
                };
                let want_item = input.output_format == OutputFormat::ItemV2;
                let has_limit = input.max_requests.is_some();
                let client = youtube_http_client(
                    &self.egress,
                    self.cookie_header.as_deref(),
                    input.max_requests,
                )?;
                if let Some(mut block) =
                    channel_proxy_block(&self.egress, input.channel_video, &video_id)
                {
                    if has_limit {
                        block.request_limit_reached = Some(false);
                        block.requests_used = Some(0);
                    }
                    return structured_result(&block);
                }
                let watch_html =
                    match fetch_youtube_watch_html(&client, &self.origin, &video_id).await {
                        Ok(html) => html,
                        Err(WatchHtmlError::LimitReached) => {
                            return get_request_limit_result(
                                &video_id,
                                want_item,
                                input.response_format,
                                client.budget(),
                                None,
                            );
                        }
                        Err(WatchHtmlError::Connector(err)) => return Err(err),
                    };
                let mut player = extract_player_response(&watch_html);
                let page_refused = watch_refusal(&watch_html, player.as_ref().ok())
                    .is_some_and(|(code, _)| code == BOT_CHECK);
                if page_refused && !input.channel_video {
                    match player_behind_bot_check(
                        &client,
                        &self.origin,
                        &watch_html,
                        player.as_ref().ok(),
                        &video_id,
                    )
                    .await
                    {
                        Ok(answer) => player = Ok(answer),
                        Err((REQUEST_LIMIT, _)) => {
                            return get_request_limit_result(
                                &video_id,
                                want_item,
                                input.response_format,
                                client.budget(),
                                None,
                            );
                        }
                        Err((code, detail)) => {
                            tracing::warn!(reason = code, detail = %detail, video_id = %video_id, "visionOS player gave no video");
                        }
                    }
                }
                if client.budget().reached() {
                    return get_request_limit_result(
                        &video_id,
                        want_item,
                        input.response_format,
                        client.budget(),
                        None,
                    );
                }
                if want_item {
                    // Per key: a video YouTube says is gone answers `gone`; one it will not
                    // play for another reason is a typed failure, never a deletion.
                    if let Some((code, reason)) = watch_refusal(&watch_html, player.as_ref().ok()) {
                        let mut batch = item_v2::unplayable_answer(&video_id, code, &reason);
                        if has_limit {
                            batch.request_limit_reached = Some(client.budget().reached());
                            batch.requests_used = Some(client.budget().used());
                        }
                        return structured_result(&batch);
                    }
                }
                let player = player?;
                classify_player_response(&player, &video_id)?;
                let mut video_info = parse_video_details(&player, &video_id)?;
                if video_info.chapters.is_empty() {
                    video_info.chapters = watch_page_chapters(&watch_html);
                }
                let chapters = video_info.chapters.clone();

                let mut transcript_unavailable_reason: Option<&'static str> = None;
                let transcript = if input.channel_video {
                    // Never dispatch another player after a challenge, or send
                    // an unattended channel job to an external downloader.
                    fetch_player_captions(
                        &client,
                        &self.origin,
                        &player,
                        &video_id,
                        player.get("captions").map(|_| watch_html.as_str()),
                        true,
                    )
                    .await
                } else {
                    fetch_transcript_with_fallback(
                        &client,
                        &self.egress,
                        &self.origin,
                        &player,
                        &video_id,
                        (!page_refused).then_some(watch_html.as_str()),
                    )
                    .await
                };
                if want_item {
                    if client.budget().reached() {
                        return structured_result(&request_limit_batch(&video_id, client.budget()));
                    }
                    let fetched = match &transcript {
                        Ok(fetched) => Ok((
                            fetched.segments.as_slice(),
                            fetched.language_code.as_str(),
                            fetched.is_generated,
                        )),
                        Err((code, detail)) => {
                            tracing::warn!(
                                reason = code,
                                detail = %detail,
                                video_id = %video_id,
                                "Failed to fetch YouTube transcript"
                            );
                            Err(*code)
                        }
                    };
                    if input.channel_video && matches!(fetched, Err("transcripts_disabled")) {
                        let item = item_v2::description_item(&video_id, &video_info);
                        if has_limit {
                            let mut batch = crate::item::ItemsBatch::default();
                            batch.items.push(item);
                            batch.request_limit_reached = Some(false);
                            batch.requests_used = Some(client.budget().used());
                            return structured_result(&batch);
                        }
                        return structured_result(&item);
                    }
                    // A video without captions yet is owed, not gone: a typed failure per key.
                    return match item_v2::video_answer(&video_id, &video_info, fetched) {
                        Ok(item) => {
                            if has_limit {
                                let mut batch = crate::item::ItemsBatch::default();
                                batch.items.push(item);
                                batch.request_limit_reached = Some(false);
                                batch.requests_used = Some(client.budget().used());
                                structured_result(&batch)
                            } else {
                                structured_result(&item)
                            }
                        }
                        Err(mut batch) => {
                            if has_limit {
                                batch.request_limit_reached = Some(client.budget().reached());
                                batch.requests_used = Some(client.budget().used());
                            }
                            structured_result(&batch)
                        }
                    };
                }
                let (chapters_out, transcript_out) = match transcript {
                    Ok(fetched) => {
                        if !chapters.is_empty() {
                            let grouped = group_timedtext_by_chapters(&chapters, &fetched.segments);
                            if !grouped.is_empty() {
                                (grouped, None)
                            } else if !fetched.text.is_empty() {
                                (Vec::new(), Some(fetched.text))
                            } else {
                                (Vec::new(), None)
                            }
                        } else if !fetched.text.is_empty() {
                            (Vec::new(), Some(fetched.text))
                        } else {
                            transcript_unavailable_reason = Some("empty_transcript");
                            (Vec::new(), None)
                        }
                    }
                    Err((code, detail)) => {
                        tracing::warn!(
                            reason = code,
                            detail = %detail,
                            video_id = %video_id,
                            "Failed to fetch YouTube transcript"
                        );
                        transcript_unavailable_reason = Some(code);
                        (Vec::new(), None)
                    }
                };

                // Only surface a reason when the transcript and chapters
                // both came back empty — if we produced chapterized content,
                // the agent already has transcript-equivalent data.
                let reason_for_response = if transcript_out.is_none() && chapters_out.is_empty() {
                    transcript_unavailable_reason.map(|s| s.to_string())
                } else {
                    None
                };

                let (request_limit_reached, requests_used) = if has_limit {
                    (
                        Some(client.budget().reached()),
                        Some(client.budget().used()),
                    )
                } else {
                    (None, None)
                };

                // Return concise or detailed based on response_format
                if input.response_format == ResponseFormat::Concise {
                    let concise_chapters: Vec<ChapterContentConcise> = chapters_out
                        .iter()
                        .map(|c| ChapterContentConcise {
                            heading: c.heading.clone(),
                            content: c.content.clone(),
                        })
                        .collect();
                    let youtube_content = YouTubeContentConcise {
                        title: video_info.title.clone(),
                        transcript: transcript_out,
                        chapters: concise_chapters,
                        transcript_unavailable_reason: reason_for_response,
                        request_limit_reached,
                        requests_used,
                    };
                    let text = serde_json::to_string(&youtube_content)?;
                    Ok(structured_result_with_text(&youtube_content, Some(text))?)
                } else {
                    let youtube_content = YouTubeContent {
                        id: video_id,
                        title: video_info.title.clone(),
                        description: video_info.description.clone(),
                        transcript: transcript_out,
                        chapters: chapters_out,
                        transcript_unavailable_reason: reason_for_response,
                        request_limit_reached,
                        requests_used,
                    };
                    let text = serde_json::to_string(&youtube_content)?;
                    Ok(structured_result_with_text(&youtube_content, Some(text))?)
                }
            }
            "search" => {
                let input: SearchVideosInput = serde_json::from_value(Value::Object(args_map))
                    .map_err(|e| ConnectorError::InvalidParams(e.to_string()))?;

                let client =
                    youtube_http_client(&self.egress, self.cookie_header.as_deref(), None)?;
                let mut mapped_results = search_youtube_native(
                    &client,
                    &input.query,
                    input.search_type,
                    input.limit as usize,
                )
                .await?;

                apply_upload_date_filter(
                    &mut mapped_results,
                    input.upload_date,
                    input.search_type,
                )?;

                apply_sort(&mut mapped_results, input.sort, input.search_type)?;

                if input.limit > 0 && mapped_results.len() > input.limit as usize {
                    mapped_results.truncate(input.limit as usize);
                }

                if input.output_format == OutputFormat::ItemV2 {
                    return structured_result(&item_v2::search_page(&mapped_results));
                }

                // Return concise or detailed based on response_format
                if input.response_format == ResponseFormat::Concise {
                    let concise_results: Vec<SearchResultItemConcise> = mapped_results
                        .iter()
                        .map(|r| match r {
                            SearchResultItem::Video(v) => {
                                // Create a snippet from description (first ~150 chars)
                                let snippet = if v.description.is_empty() {
                                    None
                                } else {
                                    let clean = v.description.replace('\n', " ");
                                    let truncated: String = clean.chars().take(150).collect();
                                    if clean.chars().count() > 150 {
                                        Some(format!("{}...", truncated))
                                    } else {
                                        Some(truncated)
                                    }
                                };
                                SearchResultItemConcise::Video(VideoSearchResultConcise {
                                    id: v.id.clone(),
                                    title: v.title.clone(),
                                    url: v.url.clone(),
                                    channel_name: v.channel_name.clone(),
                                    views: v.views,
                                    uploaded_at: v.uploaded_at.clone(),
                                    snippet,
                                })
                            }
                            SearchResultItem::Playlist(p) => {
                                SearchResultItemConcise::Playlist(PlaylistSearchResultConcise {
                                    id: p.id.clone(),
                                    title: p.title.clone(),
                                    url: p.url.clone(),
                                })
                            }
                            SearchResultItem::Channel(c) => {
                                SearchResultItemConcise::Channel(ChannelSearchResultConcise {
                                    id: c.id.clone(),
                                    title: c.title.clone(),
                                    url: c.url.clone(),
                                })
                            }
                        })
                        .collect();
                    let output = SearchVideosOutputConcise {
                        results: concise_results,
                    };
                    let text = serde_json::to_string(&output)?;
                    Ok(structured_result_with_text(&output, Some(text))?)
                } else {
                    let output = SearchVideosOutput {
                        results: mapped_results,
                    };
                    let text = serde_json::to_string(&output)?;
                    Ok(structured_result_with_text(&output, Some(text))?)
                }
            }
            "list" => {
                let input: ListVideosInput = serde_json::from_value(Value::Object(args_map))
                    .map_err(|e| ConnectorError::InvalidParams(e.to_string()))?;
                list_videos_call_result(&self.egress, &self.origin, input).await
            }
            "resolve_channel" => {
                let input: ResolveChannelInput = serde_json::from_value(Value::Object(args_map))
                    .map_err(|e| ConnectorError::InvalidParams(e.to_string()))?;

                let has_channel = input
                    .channel
                    .as_deref()
                    .map(|s| !s.trim().is_empty())
                    .unwrap_or(false);
                let has_query = input
                    .query
                    .as_deref()
                    .map(|s| !s.trim().is_empty())
                    .unwrap_or(false);
                if !has_channel && !has_query {
                    return Err(ConnectorError::InvalidParams(
                        "Provide either `channel` (a handle, URL, or UC... id to normalize) \
                         or `query` (free-text channel name to search). Example: \
                         resolve_channel(query=\"Andrew Huberman\") or \
                         resolve_channel(channel=\"@hubermanlab\")."
                            .to_string(),
                    ));
                }

                let limit = input.limit.clamp(1, 10) as usize;

                let client = YouTubeClient {
                    client: self.egress.client(|b| {
                        b.user_agent("rzn-datasourcer/0.2.x youtube-connector")
                            .timeout(std::time::Duration::from_secs(20))
                    })?,
                    budget: RequestBudget::new(None),
                };

                // If a concrete channel identifier was provided, normalize to UC... when possible.
                let resolved_channel_id = if let Some(ch) = input.channel.as_deref() {
                    resolve_channel_id_best_effort(&client, &self.origin, ch)
                        .await
                        .ok()
                        .flatten()
                } else {
                    None
                };

                // If query is provided, return ranked candidates.
                let mut candidates: Vec<ChannelCandidate> = Vec::new();
                if let Some(q) = input.query.as_deref() {
                    let qn = normalize_ws(q);
                    if !qn.is_empty() {
                        for result in
                            search_youtube_native(&client, &qn, SearchCategory::Channel, limit)
                                .await?
                        {
                            if let SearchResultItem::Channel(mapped) = result {
                                let score = score_channel_candidate(
                                    &qn,
                                    &mapped.title,
                                    mapped.verified,
                                    mapped.subscribers,
                                    input.prefer_verified,
                                );
                                candidates.push(ChannelCandidate {
                                    channel_id: mapped.id,
                                    title: mapped.title,
                                    url: mapped.url,
                                    verified: mapped.verified,
                                    subscribers: mapped.subscribers,
                                    score,
                                });
                            }
                        }

                        candidates.sort_by(|a, b| {
                            b.score.partial_cmp(&a.score).unwrap_or(Ordering::Equal)
                        });
                        candidates.truncate(limit);
                    }
                }

                let recommended = candidates.first().cloned();

                let out = ResolveChannelOutput {
                    recommended,
                    candidates,
                    resolved_channel_id,
                };
                let text = serde_json::to_string(&out)?;
                Ok(structured_result_with_text(&out, Some(text))?)
            }
            _ => Err(ConnectorError::ToolNotFound),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum YouTubeGetTarget {
    Video(String),
    Playlist(String),
    Channel(String),
}

async fn list_videos_call_result(
    egress: &Egress,
    origin: &str,
    input: ListVideosInput,
) -> Result<CallToolResult, ConnectorError> {
    let output_format = input.output_format;
    let listing = item_v2::listing_kind(&input, effective_list_source(&input)?);
    let (mut out, end) = list_videos_page(egress, origin, &input).await?;

    if output_format == OutputFormat::ItemV2 {
        return structured_result(&item_v2::listing_page(listing, &out, end));
    }

    match end {
        ListEnd::Error(error) => return Err(ConnectorError::Other(error.to_string())),
        ListEnd::Challenge(message) => return Err(ConnectorError::Other(message)),
        ListEnd::Continue(cursor) => {
            out.stop_reason = Some("continue".to_string());
            out.next_cursor = Some(cursor);
        }
        ListEnd::Exhausted => out.stop_reason = Some("exhausted".to_string()),
        ListEnd::Limit => out.stop_reason = Some("limit".to_string()),
        ListEnd::Budget => out.stop_reason = Some("budget".to_string()),
    }
    if out.entries.is_empty() && input.cursor.is_none() && out.stop_reason.as_deref() != Some("budget") {
        return Err(ConnectorError::Other(EMPTY_LIST_MESSAGE.to_string()));
    }
    let text = serde_json::to_string(&out)?;
    structured_result_with_text(&out, Some(text))
}

const EMPTY_LIST_MESSAGE: &str = "YouTube list page did not contain any video entries";

/// One call of the list tool: a page of the walk, or all of it when no `page_size` is given.
async fn list_videos_page(
    egress: &Egress,
    origin: &str,
    input: &ListVideosInput,
) -> Result<(ListVideosOutput, ListEnd), ConnectorError> {
    let source = effective_list_source(input)?;
    let has_limit = input.max_requests.is_some();
    let client = youtube_http_client(egress, None, input.max_requests)?;

    let published_after = if let Some(days) = input.published_within_days {
        Some(Utc::now() - Duration::days(days as i64))
    } else {
        input.published_after.as_deref().and_then(parse_rfc3339)
    };

    let (scope, url, channel_id, playlist_id) = match source {
        ListSource::Channel => {
            let Some(ch) = input.channel.as_deref().filter(|s| !s.trim().is_empty()) else {
                return Err(ConnectorError::InvalidParams(
                    "source='channel' requires 'channel'".to_string(),
                ));
            };
            let cid = match resolve_channel_id_best_effort(&client, origin, ch).await {
                Ok(Some(cid)) => cid,
                Ok(None) => {
                    return Err(ConnectorError::InvalidInput(
                        "Could not resolve channel_id from channel input. Provide a UC... channel \
                         ID, handle, or channel URL."
                            .to_string(),
                    ));
                }
                Err(RequestLimitReached) => {
                    return Ok((
                        ListVideosOutput {
                            entries: Vec::new(),
                            source,
                            channel_id: None,
                            channel_title: None,
                            playlist_id: None,
                            playlist_title: None,
                            stop_reason: None,
                            next_cursor: None,
                            request_limit_reached: has_limit.then_some(true),
                            requests_used: has_limit.then(|| client.budget().used()),
                        },
                        ListEnd::Budget,
                    ));
                }
            };
            (
                format!("channel:{cid}"),
                format!("{origin}/channel/{cid}/videos?hl=en"),
                Some(cid),
                None,
            )
        }
        ListSource::Playlist => {
            let Some(pl) = input.playlist.as_deref().filter(|s| !s.trim().is_empty()) else {
                return Err(ConnectorError::InvalidParams(
                    "source='playlist' requires 'playlist'".to_string(),
                ));
            };
            let pid = extract_playlist_id_from_str(pl).ok_or_else(|| {
                ConnectorError::InvalidInput(
                    "Could not parse playlist ID from playlist input. Provide a playlist ID or \
                     playlist URL."
                        .to_string(),
                )
            })?;
            (
                format!("playlist:{pid}"),
                format!("{origin}/playlist?list={pid}&hl=en"),
                None,
                Some(pid),
            )
        }
    };

    let pages = LivePages {
        client: &client,
        origin,
        url,
        source,
    };
    let request = ListRequest {
        source,
        scope: &scope,
        cursor: input.cursor.as_deref().filter(|c| !c.trim().is_empty()),
        page_size: input.page_size.map(|size| size.max(1) as usize),
        limit: input.limit,
        published_after,
    };
    let mut page = list_page(&pages, &request).await?;

    let (channel_title, playlist_title) = match source {
        ListSource::Channel => (page.title.clone(), None),
        ListSource::Playlist => (None, page.title.clone()),
    };
    finalize_list_entries(
        &mut page.videos,
        source,
        channel_id.as_deref(),
        playlist_id.as_deref(),
        playlist_title.as_deref(),
    );
    for video in &mut page.videos {
        video.index += page.first_index;
    }

    Ok((
        ListVideosOutput {
            entries: page.videos,
            source,
            channel_id,
            channel_title,
            playlist_id,
            playlist_title,
            stop_reason: None,
            next_cursor: None,
            request_limit_reached: has_limit.then(|| client.budget().reached()),
            requests_used: has_limit.then(|| client.budget().used()),
        },
        page.end,
    ))
}

fn effective_list_source(input: &ListVideosInput) -> Result<ListSource, ConnectorError> {
    let has_channel = input
        .channel
        .as_deref()
        .map(|s| !s.trim().is_empty())
        .unwrap_or(false);
    let has_playlist = input
        .playlist
        .as_deref()
        .map(|s| !s.trim().is_empty())
        .unwrap_or(false);

    match (has_channel, has_playlist) {
        (true, true) => Err(ConnectorError::InvalidParams(
            "Provide either channel or playlist, not both.".to_string(),
        )),
        (true, false) => Ok(ListSource::Channel),
        (false, true) => Ok(ListSource::Playlist),
        (false, false) => Ok(input.source),
    }
}

fn finalize_list_entries(
    videos: &mut [ListedVideo],
    source: ListSource,
    channel_id: Option<&str>,
    playlist_id: Option<&str>,
    playlist_title: Option<&str>,
) {
    for (idx, video) in videos.iter_mut().enumerate() {
        video.index = (idx + 1) as u64;
        if video.channel.is_none() {
            video.channel = video.channel_title.clone();
        }

        if source == ListSource::Channel && video.channel_id.is_none() {
            video.channel_id = channel_id.map(ToString::to_string);
        }

        if source == ListSource::Playlist {
            video.playlist_id = playlist_id.map(ToString::to_string);
            video.playlist_title = playlist_title.map(ToString::to_string);
        }
    }
}

fn resolve_get_target(input: &GetVideoDetailsInput) -> Result<YouTubeGetTarget, ConnectorError> {
    if let Some(video_id) = input.video_id.as_deref() {
        if !video_id.trim().is_empty() {
            return Ok(classify_get_identifier(video_id));
        }
    }
    if let Some(item_ref) = input.item_ref.as_deref() {
        if let Some((kind, id)) = ingest::parse_item_ref_for_connector(item_ref, "youtube") {
            return match kind.as_str() {
                "video" => Ok(YouTubeGetTarget::Video(id)),
                "playlist" => Ok(YouTubeGetTarget::Playlist(id)),
                "channel" => Ok(YouTubeGetTarget::Channel(id)),
                _ => Err(ConnectorError::InvalidParams(format!(
                    "Unsupported YouTube item_ref kind '{kind}'. Expected video, playlist, or channel."
                ))),
            };
        }
    }
    if let Some(url) = input.url.as_deref() {
        if !url.trim().is_empty() {
            return Ok(classify_get_identifier(url));
        }
    }
    Err(ConnectorError::InvalidParams(
        "Missing YouTube identifier. Provide video_id, item_ref, or url.".to_string(),
    ))
}

fn classify_get_identifier(input: &str) -> YouTubeGetTarget {
    let trimmed = input.trim();

    if is_youtube_video_url(trimmed) {
        return YouTubeGetTarget::Video(extract_video_id(trimmed));
    }
    if is_youtube_playlist_input(trimmed) {
        return YouTubeGetTarget::Playlist(trimmed.to_string());
    }
    if is_youtube_channel_input(trimmed) {
        return YouTubeGetTarget::Channel(trimmed.to_string());
    }

    YouTubeGetTarget::Video(extract_video_id(trimmed))
}

fn is_youtube_video_url(input: &str) -> bool {
    let Ok(url) = Url::parse(input) else {
        return false;
    };
    let host = url.host_str().unwrap_or_default();
    if host == "youtu.be" {
        return true;
    }
    is_youtube_host(host)
        && (url.path() == "/watch" && url.query_pairs().any(|(key, _)| key == "v")
            || url.path().starts_with("/embed/")
            || url.path().starts_with("/shorts/"))
}

fn is_youtube_playlist_input(input: &str) -> bool {
    extract_playlist_id_from_str(input).is_some() && !is_youtube_video_url(input)
}

fn is_youtube_channel_input(input: &str) -> bool {
    let trimmed = input.trim();
    if trimmed.starts_with('@') || extract_channel_id_from_str(trimmed).is_some() {
        return true;
    }

    let Ok(url) = Url::parse(trimmed) else {
        return false;
    };
    let Some(host) = url.host_str() else {
        return false;
    };
    if !is_youtube_host(host) {
        return false;
    }

    let segments = url
        .path_segments()
        .map(|segments| segments.collect::<Vec<_>>())
        .unwrap_or_default();
    matches!(
        segments.as_slice(),
        [first, ..] if first.starts_with('@') || *first == "channel" || *first == "c" || *first == "user"
    )
}

fn is_youtube_host(host: &str) -> bool {
    host == "youtube.com" || host.ends_with(".youtube.com")
}

// Helper function to extract video ID from either a full URL or just the ID
fn extract_video_id(input: &str) -> String {
    // Check if the input is a URL
    if input.starts_with("http") {
        // Try to parse as URL
        if let Ok(url) = Url::parse(input) {
            // Extract video ID from query parameters (youtube.com/watch?v=VIDEO_ID)
            if let Some(pairs) = url.query_pairs().find(|(key, _)| key == "v") {
                return pairs.1.to_string();
            }

            // Extract from path segments (youtu.be/VIDEO_ID)
            let path = url.path();
            if url.host_str() == Some("youtu.be") && path.len() > 1 {
                return path[1..].to_string();
            }

            if let Some(id) = path.strip_prefix("/embed/") {
                return id.trim_matches('/').to_string();
            }

            if let Some(id) = path.strip_prefix("/shorts/") {
                return id.trim_matches('/').to_string();
            }
        }
    }

    // If not a URL or couldn't extract ID, assume the input is already a video ID
    input.to_string()
}

fn extract_channel_id_from_str(s: &str) -> Option<String> {
    let trimmed = s.trim();
    if trimmed.starts_with("UC") && trimmed.len() >= 20 {
        return Some(trimmed.to_string());
    }

    if let Ok(url) = Url::parse(trimmed) {
        if let Some(seg) = url.path_segments() {
            let segs: Vec<_> = seg.collect();
            if let Some(idx) = segs.iter().position(|p| *p == "channel") {
                if let Some(cid) = segs.get(idx + 1) {
                    if cid.starts_with("UC") {
                        return Some((*cid).to_string());
                    }
                }
            }
        }
    }
    None
}

fn extract_playlist_id_from_str(s: &str) -> Option<String> {
    let trimmed = s.trim();
    if trimmed.starts_with("PL") || trimmed.starts_with("UU") || trimmed.starts_with("OLAK5") {
        return Some(trimmed.to_string());
    }
    if let Ok(url) = Url::parse(trimmed) {
        for (k, v) in url.query_pairs() {
            if k == "list" && !v.is_empty() {
                return Some(v.to_string());
            }
        }
    }
    None
}

async fn resolve_channel_id_best_effort(
    client: &YouTubeClient,
    origin: &str,
    channel: &str,
) -> Result<Option<String>, RequestLimitReached> {
    if let Some(cid) = extract_channel_id_from_str(channel) {
        return Ok(Some(cid));
    }

    let trimmed = channel.trim();
    let url = if trimmed.starts_with("@") {
        format!("{origin}/{}", trimmed)
    } else if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
        trimmed.to_string()
    } else {
        format!("{origin}/{}", trimmed)
    };

    let response = match client.get(url).send().await {
        Ok(resp) => resp,
        Err(SendError::LimitReached) => return Err(RequestLimitReached),
        Err(SendError::Http(_)) => return Ok(None),
    };
    let Ok(html) = response.text().await else {
        return Ok(None);
    };

    static CHANNEL_ID_RE: Lazy<Regex> = Lazy::new(|| {
        Regex::new(r#""channelId"\s*:\s*"(?P<id>UC[a-zA-Z0-9_-]{10,})""#).expect("channelId regex")
    });
    static CANONICAL_CHANNEL_RE: Lazy<Regex> = Lazy::new(|| {
        Regex::new(r#"<link\s+rel="canonical"\s+href="https://www\.youtube\.com/channel/(?P<id>UC[a-zA-Z0-9_-]{10,})""#)
            .expect("canonical channel regex")
    });
    static BROWSE_ID_RE: Lazy<Regex> = Lazy::new(|| {
        Regex::new(r#""browseId"\s*:\s*"(?P<id>UC[a-zA-Z0-9_-]{10,})""#).expect("browseId regex")
    });

    Ok(CANONICAL_CHANNEL_RE
        .captures(&html)
        .or_else(|| CHANNEL_ID_RE.captures(&html))
        .or_else(|| BROWSE_ID_RE.captures(&html))
        .and_then(|c| c.name("id").map(|m| m.as_str().to_string())))
}

const YOUTUBE_WEB_CLIENT_VERSION: &str = "2.20260114.08.00";
const YOUTUBE_LIST_MAX_PAGES: usize = 500;

#[derive(Debug, Clone)]
struct YouTubeInnertubeConfig {
    api_key: String,
    context: Value,
    client_name: String,
    client_version: String,
    visitor_data: Option<String>,
    user_agent: String,
}

#[derive(Debug)]
struct YouTubeListInitialPage {
    config: YouTubeInnertubeConfig,
    root: Value,
    fallback_channel_title: Option<String>,
    list_title: Option<String>,
}

/// How one list call ended.
#[derive(Debug, Clone, PartialEq)]
pub(super) enum ListEnd {
    /// More to read: the cursor for the next call.
    Continue(String),
    /// YouTube named no further page.
    Exhausted,
    /// The caller's total cap or the connector's own page bound cut the walk short.
    Limit,
    /// The caller's `max_requests` cap stopped the walk before its end.
    Budget,
    /// A sign-in, a consent page or a bot check answered instead of the listing.
    Challenge(String),
    Error(GetError),
}

#[derive(Debug)]
struct ListedPage {
    videos: Vec<ListedVideo>,
    title: Option<String>,
    /// Videos the walk returned before this call.
    first_index: u64,
    end: ListEnd,
}

/// Where a walk is, carried between calls. It holds a position and the marks of the native
/// pages already read (to catch a cycle of any length), never the keys.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
struct ListCursor {
    /// The scope the walk belongs to: `playlist:<id>` or `channel:<id>`.
    s: String,
    /// YouTube's continuation token for the native page to read; absent on the first page.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    t: Option<String>,
    /// Videos of that native page already returned.
    #[serde(default)]
    o: usize,
    /// Videos returned so far, for the total cap.
    #[serde(default)]
    n: u64,
    /// Native pages read so far, for the page bound.
    #[serde(default)]
    p: usize,
    /// Marks of the continuation tokens already followed.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    h: Vec<String>,
}

impl ListCursor {
    fn encode(&self) -> String {
        use base64::Engine as _;
        base64::engine::general_purpose::URL_SAFE_NO_PAD
            .encode(serde_json::to_vec(self).unwrap_or_default())
    }

    fn decode(raw: &str, scope: &str) -> Result<Self, ConnectorError> {
        use base64::Engine as _;
        let invalid = || {
            ConnectorError::InvalidParams(
                "cursor is not a next_cursor of this tool; start the listing again without it"
                    .to_string(),
            )
        };
        let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .decode(raw.trim())
            .map_err(|_| invalid())?;
        let cursor: ListCursor = serde_json::from_slice(&bytes).map_err(|_| invalid())?;
        if cursor.s != scope {
            return Err(ConnectorError::InvalidParams(format!(
                "cursor belongs to {}, not {scope}; a walk keeps one channel or playlist",
                cursor.s
            )));
        }
        Ok(cursor)
    }
}

/// A short stable mark of a continuation token (FNV-1a), so the cursor stays small.
fn token_mark(token: &str) -> String {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in token.bytes() {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!("{hash:016x}")
}

fn list_error(class: GetErrorClass, code: &str, message: impl Into<String>) -> GetError {
    GetError {
        class,
        retry_after_s: None,
        code: Some(code.to_string()),
        message: Some(message.into()),
    }
}

/// An HTTP status that is not a success, as a typed failure. `Retry-After` is kept when it is a
/// number of seconds.
fn status_error(status: u16, retry_after: Option<&str>) -> GetError {
    let class = match status {
        429 => GetErrorClass::RateLimited,
        500..=599 | 408 => GetErrorClass::Transient,
        _ => GetErrorClass::Permanent,
    };
    GetError {
        class,
        retry_after_s: retry_after.and_then(|value| value.trim().parse::<u64>().ok()),
        code: Some(format!("http_{status}")),
        message: None,
    }
}

async fn checked_response(
    sent: Result<reqwest::Response, reqwest::Error>,
) -> Result<reqwest::Response, GetError> {
    let response = sent.map_err(|error| {
        let code = if error.is_timeout() {
            "timeout"
        } else {
            "transport"
        };
        list_error(
            GetErrorClass::Transient,
            code,
            error.without_url().to_string(),
        )
    })?;
    let status = response.status();
    if status.is_success() {
        return Ok(response);
    }
    let retry_after = response
        .headers()
        .get(reqwest::header::RETRY_AFTER)
        .and_then(|value| value.to_str().ok());
    Err(status_error(status.as_u16(), retry_after))
}

fn body_error(error: reqwest::Error) -> GetError {
    list_error(
        GetErrorClass::Transient,
        "body",
        error.without_url().to_string(),
    )
}

/// The code of a read YouTube refused with its bot check. The check is on the address that asks,
/// not on the video, so the same video can be read later or from elsewhere.
const BOT_CHECK: &str = "bot_check";

/// YouTube's "Sign in to confirm you're not a bot", whichever way the apostrophe is written.
fn is_bot_check(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    lower.contains("sign in to confirm") && lower.contains("not a bot")
}

/// Whether a page that holds no listing is a sign-in, a consent page or a bot check. `url` is
/// where the redirects ended. Ask only once the listing could not be read: an ordinary page links
/// to the sign-in and consent pages too.
fn is_challenge_page(url: &Url, html: &str) -> bool {
    matches!(
        url.host_str(),
        Some("accounts.google.com" | "consent.youtube.com")
    ) || is_bot_check(html)
        || (!html.contains("ytInitialData")
            && (html.contains("consent.youtube.com")
                || html.contains("google.com/sorry")
                || html.contains("unusual traffic")))
}

/// A listing's first page, or why it is not one: YouTube asked for something first, or the page
/// could not be read.
fn read_list_page(
    url: &Url,
    html: &str,
    source: ListSource,
) -> Result<YouTubeListInitialPage, ListEnd> {
    parse_youtube_list_initial_page(html, source).map_err(|error| {
        if is_challenge_page(url, html) {
            return ListEnd::Challenge(
                "YouTube answered a sign-in, consent or bot-check page instead of the listing"
                    .to_string(),
            );
        }
        ListEnd::Error(list_error(
            GetErrorClass::Permanent,
            "youtube_data_unparsable",
            error.to_string(),
        ))
    })
}

/// Where the list engine reads YouTube's pages from: the network, or a recording in tests.
trait ListPages {
    async fn initial(&self) -> Result<YouTubeListInitialPage, ListEnd>;
    async fn continuation(
        &self,
        config: &YouTubeInnertubeConfig,
        token: &str,
    ) -> Result<Value, ListEnd>;
}

struct LivePages<'a> {
    client: &'a YouTubeClient,
    origin: &'a str,
    url: String,
    source: ListSource,
}

impl ListPages for LivePages<'_> {
    async fn initial(&self) -> Result<YouTubeListInitialPage, ListEnd> {
        let sent = match self.client.get(&self.url).send().await {
            Ok(resp) => Ok(resp),
            Err(SendError::LimitReached) => return Err(ListEnd::Budget),
            Err(SendError::Http(err)) => Err(err),
        };
        let response = checked_response(sent).await.map_err(ListEnd::Error)?;
        let url = response.url().clone();
        let html = response
            .text()
            .await
            .map_err(|error| ListEnd::Error(body_error(error)))?;
        read_list_page(&url, &html, self.source)
    }

    async fn continuation(
        &self,
        config: &YouTubeInnertubeConfig,
        token: &str,
    ) -> Result<Value, ListEnd> {
        let url = format!(
            "{}/youtubei/v1/browse?key={}&prettyPrint=false",
            self.origin, config.api_key
        );
        let mut request = self
            .client
            .post(url)
            .header("content-type", "application/json")
            .header("origin", YOUTUBE_ORIGIN)
            .header("x-youtube-client-name", &config.client_name)
            .header("x-youtube-client-version", &config.client_version)
            .header("user-agent", &config.user_agent);
        if let Some(visitor_data) = config.visitor_data.as_deref() {
            request = request.header("x-goog-visitor-id", visitor_data);
        }
        let sent = match request
            .json(&json!({
                "context": config.context,
                "continuation": token,
            }))
            .send()
            .await
        {
            Ok(resp) => Ok(resp),
            Err(SendError::LimitReached) => return Err(ListEnd::Budget),
            Err(SendError::Http(err)) => Err(err),
        };
        checked_response(sent)
            .await
            .map_err(ListEnd::Error)?
            .json()
            .await
            .map_err(|error| ListEnd::Error(body_error(error)))
    }
}

struct ListRequest<'a> {
    source: ListSource,
    scope: &'a str,
    cursor: Option<&'a str>,
    /// Videos per call; not a cap.
    page_size: Option<usize>,
    /// Cap on the whole walk.
    limit: Option<u64>,
    published_after: Option<DateTime<Utc>>,
}

/// Reads one call's worth of a channel or playlist listing. YouTube's own pages hold about a
/// hundred videos; a smaller `page_size` splits one across calls and the cursor remembers how far
/// into it the walk is. The walk ends `exhausted` only when YouTube names no further page. A
/// repeated continuation token, the page bound, the total cap and any failed read all end it
/// partial, with whatever was read.
async fn list_page<P: ListPages>(
    pages: &P,
    request: &ListRequest<'_>,
) -> Result<ListedPage, ConnectorError> {
    let mut state = match request.cursor {
        Some(raw) => ListCursor::decode(raw, request.scope)?,
        None => ListCursor {
            s: request.scope.to_string(),
            ..ListCursor::default()
        },
    };
    let first_index = state.n;
    let stopped = |videos, title, end| ListedPage {
        videos,
        title,
        first_index,
        end,
    };
    if request.limit.is_some_and(|limit| state.n >= limit) {
        return Ok(stopped(Vec::new(), None, ListEnd::Limit));
    }

    // YouTube now and then serves a first page with no entries; ask again before believing it.
    let mut attempt = 0;
    let initial = loop {
        let initial = match pages.initial().await {
            Ok(initial) => initial,
            Err(end) => return Ok(stopped(Vec::new(), None, end)),
        };
        let mut probe = Vec::new();
        append_videos_from_value(
            &initial.root,
            request.source,
            None,
            None,
            Some(1),
            &mut HashSet::new(),
            &mut probe,
        );
        let empty = probe.is_empty() && extract_continuation_token(&initial.root).is_none();
        if state.t.is_some() || !empty {
            break initial;
        }
        attempt += 1;
        if attempt >= 3 {
            return Ok(stopped(
                Vec::new(),
                initial.list_title,
                ListEnd::Error(list_error(
                    GetErrorClass::Transient,
                    "empty_list_page",
                    EMPTY_LIST_MESSAGE,
                )),
            ));
        }
    };

    let title = initial.list_title;
    let mut config = initial.config;
    let fallback_channel_title = initial.fallback_channel_title;
    let mut native = match &state.t {
        None => initial.root,
        Some(token) => match pages.continuation(&config, token).await {
            Ok(page) => page,
            Err(end) => return Ok(stopped(Vec::new(), title, end)),
        },
    };

    let mut out: Vec<ListedVideo> = Vec::new();
    let mut returned = HashSet::new();
    let end = loop {
        if let Some(visitor_data) = extract_visitor_data(&native) {
            config.visitor_data = Some(visitor_data);
        }
        let mut listed = Vec::new();
        let hit_date_cutoff = append_videos_from_value(
            &native,
            request.source,
            fallback_channel_title.as_deref(),
            request.published_after,
            None,
            &mut HashSet::new(),
            &mut listed,
        );

        let mut full = None;
        while state.o < listed.len() {
            let emitted = state.n + out.len() as u64;
            if request.limit.is_some_and(|limit| emitted >= limit) {
                full = Some(ListEnd::Limit);
                break;
            }
            if request.page_size.is_some_and(|size| out.len() >= size) {
                state.n = emitted;
                full = Some(ListEnd::Continue(state.encode()));
                break;
            }
            let video = listed[state.o].clone();
            state.o += 1;
            if returned.insert(video.id.clone()) {
                out.push(video);
            }
        }
        if let Some(end) = full {
            break end;
        }

        // This native page is read. Is there another?
        let emitted = state.n + out.len() as u64;
        if hit_date_cutoff {
            break ListEnd::Exhausted;
        }
        let Some(next) = extract_continuation_token(&native) else {
            break ListEnd::Exhausted;
        };
        let mark = token_mark(&next);
        if state.t.as_deref() == Some(next.as_str()) || state.h.contains(&mark) {
            tracing::warn!(
                scope = request.scope,
                "YouTube repeated a continuation token"
            );
            break ListEnd::Error(list_error(
                GetErrorClass::Permanent,
                "cursor_cycle",
                "YouTube repeated a continuation token; the listing is incomplete",
            ));
        }
        if state.p + 1 >= YOUTUBE_LIST_MAX_PAGES {
            break ListEnd::Limit;
        }
        if request.limit.is_some_and(|limit| emitted >= limit) {
            break ListEnd::Limit;
        }
        state.h.push(mark);
        state.t = Some(next.clone());
        state.o = 0;
        state.p += 1;
        if request.page_size.is_some_and(|size| out.len() >= size) {
            state.n = emitted;
            break ListEnd::Continue(state.encode());
        }
        native = match pages.continuation(&config, &next).await {
            Ok(page) => page,
            Err(end) => break end,
        };
    };

    Ok(stopped(out, title, end))
}

async fn fetch_youtube_html(client: &YouTubeClient, url: &str) -> Result<String, ConnectorError> {
    client
        .get(url)
        .send()
        .await
        .map_err(SendError::into_connector_error)?
        .error_for_status()
        .map_err(ConnectorError::HttpRequest)?
        .text()
        .await
        .map_err(ConnectorError::HttpRequest)
}

fn parse_youtube_list_initial_page(
    html: &str,
    source: ListSource,
) -> Result<YouTubeListInitialPage, ConnectorError> {
    let initial_data = extract_json_object_after_marker(html, "var ytInitialData = ")
        .or_else(|| extract_json_object_after_marker(html, "window[\"ytInitialData\"] = "))
        .ok_or_else(|| {
            ConnectorError::Other(
                "Could not find ytInitialData in the YouTube list page".to_string(),
            )
        })?;

    let data: Value =
        serde_json::from_str(initial_data).map_err(|e| ConnectorError::Other(e.to_string()))?;
    let config = extract_innertube_config(html)?;
    let fallback_channel_title = data
        .get("metadata")
        .and_then(|value| value.get("channelMetadataRenderer"))
        .and_then(|value| value.get("title"))
        .and_then(Value::as_str)
        .map(ToString::to_string);
    let list_title = match source {
        ListSource::Channel => fallback_channel_title.clone(),
        ListSource::Playlist => extract_playlist_title(&data),
    };
    let root = match source {
        ListSource::Channel => selected_channel_tab_content(&data).unwrap_or(&data).clone(),
        ListSource::Playlist => selected_playlist_content(&data).unwrap_or(&data).clone(),
    };

    Ok(YouTubeListInitialPage {
        config,
        root,
        fallback_channel_title,
        list_title,
    })
}

#[cfg(test)]
fn parse_channel_videos_from_page(html: &str) -> Result<Vec<ListedVideo>, ConnectorError> {
    let initial_data = extract_json_object_after_marker(html, "var ytInitialData = ")
        .or_else(|| extract_json_object_after_marker(html, "window[\"ytInitialData\"] = "))
        .ok_or_else(|| {
            ConnectorError::Other(
                "Could not find ytInitialData in the YouTube channel videos page".to_string(),
            )
        })?;
    let data: Value =
        serde_json::from_str(initial_data).map_err(|e| ConnectorError::Other(e.to_string()))?;
    let fallback_channel_title = data
        .get("metadata")
        .and_then(|value| value.get("channelMetadataRenderer"))
        .and_then(|value| value.get("title"))
        .and_then(Value::as_str)
        .map(ToString::to_string);
    let root = selected_channel_tab_content(&data).unwrap_or(&data);

    let mut seen_ids = HashSet::new();
    let mut videos = Vec::new();
    let _ = append_videos_from_value(
        root,
        ListSource::Channel,
        fallback_channel_title.as_deref(),
        None,
        None,
        &mut seen_ids,
        &mut videos,
    );
    if videos.is_empty() {
        return Err(ConnectorError::Other(
            "YouTube channel videos page did not contain any video entries".to_string(),
        ));
    }

    Ok(videos)
}

fn append_videos_from_value(
    value: &Value,
    source: ListSource,
    fallback_channel_title: Option<&str>,
    published_after: Option<DateTime<Utc>>,
    max_items: Option<usize>,
    seen_ids: &mut HashSet<String>,
    videos: &mut Vec<ListedVideo>,
) -> bool {
    let mut renderers = Vec::new();
    match source {
        ListSource::Channel => collect_video_renderers(value, &mut renderers),
        ListSource::Playlist => collect_playlist_video_renderers(value, &mut renderers),
    }

    let mut dated = 0usize;
    let mut older_than_cutoff = 0usize;

    for renderer in renderers {
        if max_items.is_some_and(|max| videos.len() >= max) {
            break;
        }

        let video = match source {
            ListSource::Channel => listed_video_from_renderer(renderer, fallback_channel_title),
            ListSource::Playlist => listed_video_from_playlist_renderer(renderer),
        };
        let Some(video) = video else {
            continue;
        };

        let published_at = listed_video_published_at(&video);
        if let Some(dt) = published_at {
            dated += 1;
            if published_after.is_some_and(|after| dt < after) {
                older_than_cutoff += 1;
            }
        }
        if let Some(after) = published_after {
            if published_at.map(|dt| dt < after).unwrap_or(true) {
                continue;
            }
        }
        if seen_ids.insert(video.id.clone()) {
            videos.push(video);
        }
    }

    source == ListSource::Channel
        && published_after.is_some()
        && dated > 0
        && dated == older_than_cutoff
}

fn extract_innertube_config(html: &str) -> Result<YouTubeInnertubeConfig, ConnectorError> {
    let ytcfg = extract_json_objects_after_marker(html, "ytcfg.set(")
        .into_iter()
        .filter_map(|raw| serde_json::from_str::<Value>(raw).ok())
        .find(|cfg| {
            cfg.get("INNERTUBE_API_KEY")
                .and_then(Value::as_str)
                .is_some()
        })
        .ok_or_else(|| {
            ConnectorError::Other("Could not find YouTube Innertube config in page".to_string())
        })?;

    let api_key = ytcfg
        .get("INNERTUBE_API_KEY")
        .and_then(Value::as_str)
        .ok_or_else(|| {
            ConnectorError::Other("YouTube page did not include INNERTUBE_API_KEY".to_string())
        })?
        .to_string();
    let client_version = ytcfg
        .get("INNERTUBE_CLIENT_VERSION")
        .and_then(Value::as_str)
        .or_else(|| {
            ytcfg
                .get("INNERTUBE_CONTEXT")
                .and_then(|value| value.get("client"))
                .and_then(|value| value.get("clientVersion"))
                .and_then(Value::as_str)
        })
        .unwrap_or(YOUTUBE_WEB_CLIENT_VERSION)
        .to_string();
    let client_name = ytcfg
        .get("INNERTUBE_CONTEXT_CLIENT_NAME")
        .and_then(|value| {
            value
                .as_u64()
                .map(|n| n.to_string())
                .or_else(|| value.as_str().map(ToString::to_string))
        })
        .unwrap_or_else(|| "1".to_string());
    let user_agent = ytcfg
        .get("INNERTUBE_CONTEXT")
        .and_then(|value| value.get("client"))
        .and_then(|value| value.get("userAgent"))
        .and_then(Value::as_str)
        .unwrap_or(
            "Mozilla/5.0 (Windows NT 10.0; Win64; x64) \
AppleWebKit/537.36 (KHTML, like Gecko) Chrome/121.0.0.0 Safari/537.36",
        )
        .to_string();
    let visitor_data = ytcfg
        .get("VISITOR_DATA")
        .and_then(Value::as_str)
        .or_else(|| {
            ytcfg
                .get("INNERTUBE_CONTEXT")
                .and_then(|value| value.get("client"))
                .and_then(|value| value.get("visitorData"))
                .and_then(Value::as_str)
        })
        .map(ToString::to_string);
    let mut context = ytcfg
        .get("INNERTUBE_CONTEXT")
        .cloned()
        .unwrap_or_else(|| default_innertube_context(&client_version));
    normalize_innertube_context(&mut context, &client_version, visitor_data.as_deref());

    Ok(YouTubeInnertubeConfig {
        api_key,
        context,
        client_name,
        client_version,
        visitor_data,
        user_agent,
    })
}

fn default_innertube_context(client_version: &str) -> Value {
    json!({
        "client": {
            "clientName": "WEB",
            "clientVersion": client_version,
            "hl": "en",
            "gl": "US",
            "timeZone": "UTC",
            "utcOffsetMinutes": 0
        }
    })
}

fn normalize_innertube_context(
    context: &mut Value,
    client_version: &str,
    visitor_data: Option<&str>,
) {
    let Some(context_obj) = context.as_object_mut() else {
        *context = default_innertube_context(client_version);
        return;
    };
    let client = context_obj
        .entry("client")
        .or_insert_with(|| json!({}))
        .as_object_mut();
    let Some(client_obj) = client else {
        context_obj.insert(
            "client".to_string(),
            json!({
                "clientName": "WEB",
                "clientVersion": client_version,
                "hl": "en",
                "gl": "US",
                "timeZone": "UTC",
                "utcOffsetMinutes": 0
            }),
        );
        return;
    };
    client_obj
        .entry("clientName")
        .or_insert_with(|| json!("WEB"));
    client_obj
        .entry("clientVersion")
        .or_insert_with(|| json!(client_version));
    client_obj.entry("hl").or_insert_with(|| json!("en"));
    client_obj.entry("gl").or_insert_with(|| json!("US"));
    client_obj.entry("timeZone").or_insert_with(|| json!("UTC"));
    client_obj
        .entry("utcOffsetMinutes")
        .or_insert_with(|| json!(0));
    if let Some(visitor_data) = visitor_data {
        client_obj
            .entry("visitorData")
            .or_insert_with(|| json!(visitor_data));
    }
}

fn extract_visitor_data(value: &Value) -> Option<String> {
    value
        .get("responseContext")
        .and_then(|value| value.get("visitorData"))
        .and_then(Value::as_str)
        .map(ToString::to_string)
}

fn extract_json_object_after_marker<'a>(html: &'a str, marker: &str) -> Option<&'a str> {
    let marker_start = html.find(marker)?;
    let search_start = marker_start + marker.len();
    let json_start = search_start + html[search_start..].find('{')?;
    extract_json_object_at(html, json_start)
}

fn extract_json_objects_after_marker<'a>(html: &'a str, marker: &str) -> Vec<&'a str> {
    let mut out = Vec::new();
    let mut offset = 0usize;
    while let Some(marker_start) = html[offset..].find(marker) {
        let search_start = offset + marker_start + marker.len();
        let Some(relative_json_start) = html[search_start..].find('{') else {
            break;
        };
        let json_start = search_start + relative_json_start;
        if let Some(raw) = extract_json_object_at(html, json_start) {
            out.push(raw);
            offset = json_start + raw.len();
        } else {
            offset = search_start;
        }
    }
    out
}

fn extract_json_object_at(html: &str, json_start: usize) -> Option<&str> {
    let bytes = html.as_bytes();
    let mut depth = 0usize;
    let mut in_string = false;
    let mut escaped = false;

    for (idx, byte) in bytes.iter().enumerate().skip(json_start) {
        if in_string {
            if escaped {
                escaped = false;
                continue;
            }
            match byte {
                b'\\' => escaped = true,
                b'"' => in_string = false,
                _ => {}
            }
            continue;
        }

        match byte {
            b'"' => in_string = true,
            b'{' => depth += 1,
            b'}' => {
                if depth == 0 {
                    return None;
                }
                depth -= 1;
                if depth == 0 {
                    return Some(&html[json_start..=idx]);
                }
            }
            _ => {}
        }
    }

    None
}

fn selected_channel_tab_content(data: &Value) -> Option<&Value> {
    let tabs = data
        .get("contents")?
        .get("twoColumnBrowseResultsRenderer")?
        .get("tabs")?
        .as_array()?;

    tabs.iter()
        .find_map(|tab| {
            let renderer = tab.get("tabRenderer")?;
            let is_videos_tab = renderer
                .get("title")
                .and_then(Value::as_str)
                .map(|title| title.eq_ignore_ascii_case("Videos"))
                .unwrap_or(false);
            if is_videos_tab {
                renderer.get("content")
            } else {
                None
            }
        })
        .or_else(|| {
            tabs.iter().find_map(|tab| {
                let renderer = tab.get("tabRenderer")?;
                let is_selected = renderer
                    .get("selected")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                if is_selected {
                    renderer.get("content")
                } else {
                    None
                }
            })
        })
}

fn selected_playlist_content(data: &Value) -> Option<&Value> {
    data.get("contents")?
        .get("twoColumnBrowseResultsRenderer")?
        .get("tabs")?
        .as_array()?
        .iter()
        .find_map(|tab| {
            let renderer = tab.get("tabRenderer")?;
            let is_selected = renderer
                .get("selected")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            if is_selected {
                renderer.get("content")
            } else {
                None
            }
        })
}

fn extract_playlist_title(data: &Value) -> Option<String> {
    data.get("metadata")
        .and_then(|value| value.get("playlistMetadataRenderer"))
        .and_then(|value| value.get("title"))
        .and_then(json_title)
        .or_else(|| find_renderer_title(data, "playlistHeaderRenderer"))
        .or_else(|| find_renderer_title(data, "playlistSidebarPrimaryInfoRenderer"))
}

fn find_renderer_title(value: &Value, renderer_key: &str) -> Option<String> {
    match value {
        Value::Object(map) => {
            if let Some(renderer) = map.get(renderer_key) {
                if let Some(title) = renderer.get("title").and_then(json_title) {
                    return Some(title);
                }
            }
            map.values()
                .find_map(|child| find_renderer_title(child, renderer_key))
        }
        Value::Array(items) => items
            .iter()
            .find_map(|child| find_renderer_title(child, renderer_key)),
        _ => None,
    }
}

fn collect_video_renderers<'a>(value: &'a Value, out: &mut Vec<&'a Value>) {
    match value {
        Value::Object(map) => {
            if let Some(renderer) = map.get("videoRenderer") {
                out.push(renderer);
                return;
            }
            if let Some(renderer) = map.get("lockupViewModel") {
                if renderer
                    .get("contentType")
                    .and_then(Value::as_str)
                    .is_some_and(|content_type| content_type == "LOCKUP_CONTENT_TYPE_VIDEO")
                {
                    out.push(renderer);
                    return;
                }
            }
            for child in map.values() {
                collect_video_renderers(child, out);
            }
        }
        Value::Array(items) => {
            for item in items {
                collect_video_renderers(item, out);
            }
        }
        _ => {}
    }
}

fn collect_playlist_video_renderers<'a>(value: &'a Value, out: &mut Vec<&'a Value>) {
    match value {
        Value::Object(map) => {
            if let Some(renderer) = map.get("playlistVideoRenderer") {
                out.push(renderer);
                return;
            }
            if let Some(renderer) = map.get("playlistPanelVideoRenderer") {
                out.push(renderer);
                return;
            }
            // Playlist pages render their entries as video lockups since late 2026.
            if let Some(renderer) = map.get("lockupViewModel") {
                if renderer.get("contentType").and_then(Value::as_str)
                    == Some("LOCKUP_CONTENT_TYPE_VIDEO")
                {
                    out.push(renderer);
                    return;
                }
            }
            for child in map.values() {
                collect_playlist_video_renderers(child, out);
            }
        }
        Value::Array(items) => {
            for item in items {
                collect_playlist_video_renderers(item, out);
            }
        }
        _ => {}
    }
}

fn extract_channel_id_from_value(value: &Value) -> Option<String> {
    match value {
        Value::Object(map) => {
            if let Some(id) = map.get("browseId").and_then(Value::as_str) {
                if id.starts_with("UC") {
                    return Some(id.to_string());
                }
            }
            for child in map.values() {
                if let Some(id) = extract_channel_id_from_value(child) {
                    return Some(id);
                }
            }
            None
        }
        Value::Array(items) => items.iter().find_map(extract_channel_id_from_value),
        _ => None,
    }
}

fn listed_video_from_renderer(
    renderer: &Value,
    fallback_channel_title: Option<&str>,
) -> Option<ListedVideo> {
    if renderer.get("contentType").and_then(Value::as_str) == Some("LOCKUP_CONTENT_TYPE_VIDEO") {
        return listed_video_from_lockup_view_model(renderer, fallback_channel_title);
    }

    let id = renderer.get("videoId")?.as_str()?.to_string();
    let title = json_text(renderer.get("title")?)?;
    let published_at = renderer
        .get("publishedTimeText")
        .and_then(json_text)
        .or_else(|| {
            renderer
                .get("upcomingEventData")
                .and_then(|value| value.get("startTime"))
                .and_then(Value::as_str)
                .and_then(|raw| raw.parse::<i64>().ok())
                .and_then(|unix_seconds| DateTime::<Utc>::from_timestamp(unix_seconds, 0))
                .map(|dt| dt.to_rfc3339())
        });
    let published_label = published_at.clone().filter(|raw| is_relative_time(raw));
    let channel_title = renderer
        .get("ownerText")
        .and_then(json_text)
        .or_else(|| renderer.get("longBylineText").and_then(json_text))
        .or_else(|| fallback_channel_title.map(ToString::to_string));
    let channel_id = extract_channel_id_from_value(renderer);

    Some(ListedVideo {
        index: 0,
        url: format!("https://www.youtube.com/watch?v={id}"),
        id,
        title,
        published_label,
        published_at,
        channel: channel_title.clone(),
        channel_title,
        channel_id,
        playlist_id: None,
        playlist_title: None,
    })
}

fn listed_video_from_lockup_view_model(
    renderer: &Value,
    fallback_channel_title: Option<&str>,
) -> Option<ListedVideo> {
    let id = renderer
        .get("contentId")
        .and_then(Value::as_str)
        .or_else(|| {
            renderer
                .get("rendererContext")
                .and_then(|value| value.get("commandContext"))
                .and_then(|value| value.get("onTap"))
                .and_then(|value| value.get("innertubeCommand"))
                .and_then(|value| value.get("watchEndpoint"))
                .and_then(|value| value.get("videoId"))
                .and_then(Value::as_str)
        })?
        .to_string();
    let title = renderer
        .get("metadata")
        .and_then(|value| value.get("lockupMetadataViewModel"))
        .and_then(|value| value.get("title"))
        .and_then(view_model_text)?;
    let parts = lockup_metadata_text_parts(renderer);
    let published_label = parts.iter().find(|text| is_relative_time(text)).cloned();
    let published_at = parts.iter().find_map(|text| parse_video_date(text));
    let channel_title = fallback_channel_title.map(ToString::to_string);
    let channel_id = extract_channel_id_from_value(renderer);

    Some(ListedVideo {
        index: 0,
        url: format!("https://www.youtube.com/watch?v={id}"),
        id,
        title,
        published_label,
        published_at,
        channel: channel_title.clone(),
        channel_title,
        channel_id,
        playlist_id: None,
        playlist_title: None,
    })
}

fn listed_video_from_playlist_renderer(renderer: &Value) -> Option<ListedVideo> {
    if renderer.get("contentType").is_some() {
        return listed_video_from_lockup_view_model(renderer, None);
    }
    let id = renderer
        .get("videoId")
        .or_else(|| renderer.get("video_id"))?
        .as_str()?
        .to_string();
    let title = renderer
        .get("title")
        .and_then(json_text)
        .or_else(|| renderer.get("headline").and_then(json_text))?;
    let channel_title = renderer
        .get("shortBylineText")
        .and_then(json_text)
        .or_else(|| renderer.get("longBylineText").and_then(json_text))
        .or_else(|| renderer.get("ownerText").and_then(json_text));
    let channel_id = extract_channel_id_from_value(renderer);
    let published_text = renderer.get("publishedTimeText").and_then(json_text);
    let published_label = published_text.clone().filter(|raw| is_relative_time(raw));
    let published_at = published_text.and_then(|raw| parse_video_date(&raw));

    Some(ListedVideo {
        index: 0,
        url: format!("https://www.youtube.com/watch?v={id}"),
        id,
        title,
        published_label,
        published_at,
        channel: channel_title.clone(),
        channel_title,
        channel_id,
        playlist_id: None,
        playlist_title: None,
    })
}

fn extract_continuation_token(value: &Value) -> Option<String> {
    match value {
        Value::Object(map) => {
            if let Some(token) = map
                .get("continuationCommand")
                .and_then(|value| value.get("token"))
                .and_then(Value::as_str)
            {
                return Some(token.to_string());
            }
            if let Some(token) = map
                .get("continuationEndpoint")
                .and_then(|value| value.get("continuationCommand"))
                .and_then(|value| value.get("token"))
                .and_then(Value::as_str)
            {
                return Some(token.to_string());
            }
            for child in map.values() {
                if let Some(token) = extract_continuation_token(child) {
                    return Some(token);
                }
            }
            None
        }
        Value::Array(items) => items.iter().find_map(extract_continuation_token),
        _ => None,
    }
}

fn json_text(value: &Value) -> Option<String> {
    if let Some(simple) = value.get("simpleText").and_then(Value::as_str) {
        let text = normalize_ws(simple);
        if !text.is_empty() {
            return Some(text);
        }
    }

    let runs = value.get("runs")?.as_array()?;
    let text = runs
        .iter()
        .filter_map(|run| run.get("text").and_then(Value::as_str))
        .collect::<String>();
    let text = normalize_ws(&text);
    if text.is_empty() {
        None
    } else {
        Some(text)
    }
}

fn json_title(value: &Value) -> Option<String> {
    if let Some(text) = value.as_str().map(normalize_ws).filter(|s| !s.is_empty()) {
        return Some(text);
    }

    json_text(value)
}

fn view_model_text(value: &Value) -> Option<String> {
    value
        .get("content")
        .and_then(Value::as_str)
        .map(normalize_ws)
        .filter(|text| !text.is_empty())
        .or_else(|| json_title(value))
}

fn lockup_metadata_text_parts(renderer: &Value) -> Vec<String> {
    let rows = renderer
        .get("metadata")
        .and_then(|value| value.get("lockupMetadataViewModel"))
        .and_then(|value| value.get("metadata"))
        .and_then(|value| value.get("contentMetadataViewModel"))
        .and_then(|value| value.get("metadataRows"))
        .and_then(Value::as_array);
    let Some(rows) = rows else {
        return Vec::new();
    };

    rows.iter()
        .flat_map(|row| {
            row.get("metadataParts")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
        })
        .filter_map(|part| {
            part.get("text")
                .and_then(view_model_text)
                .or_else(|| {
                    part.get("accessibilityLabel")
                        .and_then(Value::as_str)
                        .map(normalize_ws)
                })
                .filter(|text| !text.is_empty())
        })
        .collect()
}

async fn search_youtube_native(
    client: &YouTubeClient,
    query: &str,
    category: SearchCategory,
    limit: usize,
) -> Result<Vec<SearchResultItem>, ConnectorError> {
    if query.trim().is_empty() {
        return Err(ConnectorError::InvalidParams(
            "YouTube search query cannot be empty".to_string(),
        ));
    }
    if limit == 0 {
        return Ok(Vec::new());
    }

    let mut url = Url::parse("https://www.youtube.com/results")
        .map_err(|e| ConnectorError::Other(e.to_string()))?;
    url.query_pairs_mut()
        .append_pair("search_query", query)
        .append_pair("hl", "en");
    let html = fetch_youtube_html(client, url.as_str()).await?;
    let raw = extract_json_object_after_marker(&html, "var ytInitialData = ")
        .or_else(|| extract_json_object_after_marker(&html, "window[\"ytInitialData\"] = "))
        .ok_or_else(|| {
            ConnectorError::Other("YouTube search page did not contain ytInitialData".to_string())
        })?;
    let root: Value =
        serde_json::from_str(raw).map_err(|e| ConnectorError::Other(e.to_string()))?;

    let mut results = Vec::new();
    collect_search_results(&root, category, limit, &mut results);
    // ponytail: one results page; add Innertube continuations only if callers need deeper search.
    Ok(results)
}

fn collect_search_results(
    value: &Value,
    category: SearchCategory,
    limit: usize,
    out: &mut Vec<SearchResultItem>,
) {
    if out.len() >= limit {
        return;
    }
    match value {
        Value::Object(map) => {
            let result = if matches!(category, SearchCategory::Video | SearchCategory::All) {
                map.get("videoRenderer")
                    .and_then(video_search_result)
                    .map(SearchResultItem::Video)
            } else {
                None
            }
            .or_else(|| {
                matches!(category, SearchCategory::Playlist | SearchCategory::All)
                    .then(|| map.get("playlistRenderer").and_then(playlist_search_result))
                    .flatten()
                    .map(SearchResultItem::Playlist)
            })
            .or_else(|| {
                matches!(category, SearchCategory::Channel | SearchCategory::All)
                    .then(|| map.get("channelRenderer").and_then(channel_search_result))
                    .flatten()
                    .map(SearchResultItem::Channel)
            });
            if let Some(result) = result {
                out.push(result);
            }
            for child in map.values() {
                collect_search_results(child, category, limit, out);
            }
        }
        Value::Array(items) => {
            for child in items {
                collect_search_results(child, category, limit, out);
            }
        }
        _ => {}
    }
}

fn video_search_result(renderer: &Value) -> Option<VideoSearchResult> {
    let id = renderer.get("videoId")?.as_str()?.to_string();
    Some(VideoSearchResult {
        title: renderer.get("title").and_then(json_title)?,
        description: renderer
            .get("detailedMetadataSnippets")
            .and_then(Value::as_array)
            .and_then(|items| items.first())
            .and_then(|item| item.get("snippetText"))
            .and_then(json_title)
            .or_else(|| renderer.get("descriptionSnippet").and_then(json_title))
            .unwrap_or_default(),
        thumbnail: first_thumbnail_url(renderer),
        url: format!("https://www.youtube.com/watch?v={id}"),
        duration_seconds: renderer
            .get("lengthText")
            .and_then(json_title)
            .as_deref()
            .map(parse_duration_seconds)
            .unwrap_or_default(),
        views: renderer
            .get("viewCountText")
            .and_then(json_title)
            .as_deref()
            .map(parse_abbreviated_count)
            .unwrap_or_default(),
        uploaded_at: renderer.get("publishedTimeText").and_then(json_title),
        channel_name: renderer
            .get("ownerText")
            .and_then(json_title)
            .or_else(|| renderer.get("longBylineText").and_then(json_title))
            .unwrap_or_default(),
        id,
    })
}

fn playlist_search_result(renderer: &Value) -> Option<PlaylistSearchResult> {
    let id = renderer.get("playlistId")?.as_str()?.to_string();
    let channel_id = renderer
        .pointer("/shortBylineText/runs/0/navigationEndpoint/browseEndpoint/browseId")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let channel_title = renderer
        .get("shortBylineText")
        .and_then(json_title)
        .unwrap_or_default();
    Some(PlaylistSearchResult {
        title: renderer.get("title").and_then(json_title)?,
        url: format!("https://www.youtube.com/playlist?list={id}"),
        thumbnail: first_thumbnail_url(renderer),
        channel: ChannelSearchResult {
            url: if channel_id.is_empty() {
                String::new()
            } else {
                format!("https://www.youtube.com/channel/{channel_id}")
            },
            id: channel_id,
            title: channel_title,
            thumbnail: String::new(),
            verified: false,
            subscribers: 0,
        },
        video_count: renderer
            .get("videoCount")
            .and_then(Value::as_str)
            .and_then(|value| value.parse().ok())
            .or_else(|| {
                renderer
                    .get("videoCountText")
                    .and_then(json_title)
                    .as_deref()
                    .map(parse_abbreviated_count)
            })
            .unwrap_or_default(),
        views: 0,
        last_update: None,
        id,
    })
}

fn channel_search_result(renderer: &Value) -> Option<ChannelSearchResult> {
    let id = renderer.get("channelId")?.as_str()?.to_string();
    let verified = renderer
        .get("ownerBadges")
        .and_then(Value::as_array)
        .is_some_and(|badges| {
            badges.iter().any(|badge| {
                badge
                    .pointer("/metadataBadgeRenderer/style")
                    .and_then(Value::as_str)
                    .is_some_and(|style| style.contains("VERIFIED"))
            })
        });
    Some(ChannelSearchResult {
        title: renderer.get("title").and_then(json_title)?,
        url: renderer
            .pointer("/navigationEndpoint/browseEndpoint/canonicalBaseUrl")
            .and_then(Value::as_str)
            .map(|path| format!("https://www.youtube.com{path}"))
            .unwrap_or_else(|| format!("https://www.youtube.com/channel/{id}")),
        thumbnail: first_thumbnail_url(renderer),
        subscribers: renderer
            .get("subscriberCountText")
            .and_then(json_title)
            .as_deref()
            .map(parse_abbreviated_count)
            .unwrap_or_default(),
        id,
        verified,
    })
}

fn first_thumbnail_url(renderer: &Value) -> String {
    renderer
        .pointer("/thumbnail/thumbnails/0/url")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string()
}

fn parse_duration_seconds(raw: &str) -> u64 {
    raw.split(':').fold(0, |total, part| {
        total
            .saturating_mul(60)
            .saturating_add(part.trim().parse::<u64>().unwrap_or_default())
    })
}

fn parse_abbreviated_count(raw: &str) -> u64 {
    let token = raw
        .split_whitespace()
        .find(|token| token.chars().any(|ch| ch.is_ascii_digit()))
        .unwrap_or("0")
        .replace(',', "");
    let (number, multiplier) = match token.chars().last() {
        Some('K' | 'k') => (&token[..token.len() - 1], 1_000.0),
        Some('M' | 'm') => (&token[..token.len() - 1], 1_000_000.0),
        Some('B' | 'b') => (&token[..token.len() - 1], 1_000_000_000.0),
        _ => (token.as_str(), 1.0),
    };
    (number.parse::<f64>().unwrap_or_default() * multiplier) as u64
}

const REQUEST_LIMIT: &str = "request_limit";

#[derive(Debug, Clone, Copy)]
struct RequestLimitReached;

#[derive(Debug)]
struct RequestLimitError;

impl std::fmt::Display for RequestLimitError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("YouTube request limit reached")
    }
}

impl std::error::Error for RequestLimitError {}

/// Shared per-call counter and hard ceiling for every outgoing HTTP request (including retries
/// and each redirect hop). A slot is reserved before any request leaves the process.
#[derive(Clone, Debug)]
struct RequestBudget {
    used: Arc<AtomicU32>,
    limit: Option<u32>,
    reached: Arc<AtomicBool>,
}

impl RequestBudget {
    fn new(limit: Option<u32>) -> Self {
        Self {
            used: Arc::new(AtomicU32::new(0)),
            limit,
            reached: Arc::new(AtomicBool::new(false)),
        }
    }

    fn has_limit(&self) -> bool {
        self.limit.is_some()
    }

    fn used(&self) -> u32 {
        self.used.load(AtomicOrdering::SeqCst)
    }

    fn reached(&self) -> bool {
        self.reached.load(AtomicOrdering::SeqCst)
    }

    fn try_take(&self) -> Result<(), RequestLimitReached> {
        match self.limit {
            None => {
                self.used.fetch_add(1, AtomicOrdering::SeqCst);
                Ok(())
            }
            Some(limit) => {
                let mut current = self.used.load(AtomicOrdering::SeqCst);
                loop {
                    if current >= limit {
                        self.reached.store(true, AtomicOrdering::SeqCst);
                        return Err(RequestLimitReached);
                    }
                    match self.used.compare_exchange_weak(
                        current,
                        current + 1,
                        AtomicOrdering::SeqCst,
                        AtomicOrdering::SeqCst,
                    ) {
                        Ok(_) => return Ok(()),
                        Err(observed) => current = observed,
                    }
                }
            }
        }
    }
}

#[derive(Debug)]
enum SendError {
    LimitReached,
    Http(reqwest::Error),
}

impl SendError {
    fn into_connector_error(self) -> ConnectorError {
        match self {
            SendError::LimitReached => {
                ConnectorError::Other("YouTube request limit reached".to_string())
            }
            SendError::Http(err) => ConnectorError::HttpRequest(err),
        }
    }
}

/// Outbound HTTP client for one YouTube call. The inner `reqwest::Client` stays private so every
/// request and redirect hop goes through the shared [`RequestBudget`].
#[derive(Clone)]
struct YouTubeClient {
    client: HttpClient,
    budget: RequestBudget,
}

impl YouTubeClient {
    fn get(&self, url: impl reqwest::IntoUrl) -> BudgetedRequest<'_> {
        BudgetedRequest {
            builder: self.client.get(url),
            budget: &self.budget,
        }
    }

    fn post(&self, url: impl reqwest::IntoUrl) -> BudgetedRequest<'_> {
        BudgetedRequest {
            builder: self.client.post(url),
            budget: &self.budget,
        }
    }

    fn budget(&self) -> &RequestBudget {
        &self.budget
    }

    fn has_limit(&self) -> bool {
        self.budget.has_limit()
    }
}

fn is_request_limit_error(err: &(dyn std::error::Error + 'static)) -> bool {
    let mut current: Option<&(dyn std::error::Error + 'static)> = Some(err);
    while let Some(source) = current {
        if source.is::<RequestLimitError>() {
            return true;
        }
        current = source.source();
    }
    false
}

struct BudgetedRequest<'a> {
    builder: reqwest::RequestBuilder,
    budget: &'a RequestBudget,
}

impl<'a> BudgetedRequest<'a> {
    fn header(mut self, key: &str, value: impl AsRef<str>) -> Self {
        self.builder = self.builder.header(key, value.as_ref());
        self
    }

    fn json<T: Serialize + ?Sized>(mut self, json: &T) -> Self {
        self.builder = self.builder.json(json);
        self
    }

    async fn send(self) -> Result<reqwest::Response, SendError> {
        self.budget.try_take().map_err(|_| SendError::LimitReached)?;
        match self.builder.send().await {
            Ok(response) => Ok(response),
            Err(err) => {
                if is_request_limit_error(&err) {
                    Err(SendError::LimitReached)
                } else {
                    Err(SendError::Http(err))
                }
            }
        }
    }
}

enum WatchHtmlError {
    LimitReached,
    Connector(ConnectorError),
}

fn request_limit_batch(video_id: &str, budget: &RequestBudget) -> crate::item::ItemsBatch {
    let mut batch = crate::item::ItemsBatch::default();
    batch.failed.insert(
        item_v2::video_key(video_id),
        GetError {
            class: GetErrorClass::Transient,
            retry_after_s: None,
            code: Some(REQUEST_LIMIT.to_string()),
            message: Some("request limit reached".to_string()),
        },
    );
    batch.request_limit_reached = Some(true);
    batch.requests_used = Some(budget.used());
    batch
}

fn get_request_limit_result(
    video_id: &str,
    want_item: bool,
    response_format: ResponseFormat,
    budget: &RequestBudget,
    info: Option<&YouTubeVideoDetails>,
) -> Result<CallToolResult, ConnectorError> {
    if want_item {
        return structured_result(&request_limit_batch(video_id, budget));
    }
    let title = info.map(|i| i.title.clone()).unwrap_or_default();
    let description = info.map(|i| i.description.clone()).unwrap_or_default();
    if response_format == ResponseFormat::Concise {
        let out = YouTubeContentConcise {
            title,
            transcript: None,
            chapters: Vec::new(),
            transcript_unavailable_reason: Some(REQUEST_LIMIT.to_string()),
            request_limit_reached: Some(true),
            requests_used: Some(budget.used()),
        };
        let text = serde_json::to_string(&out)?;
        structured_result_with_text(&out, Some(text))
    } else {
        let out = YouTubeContent {
            id: video_id.to_string(),
            title,
            description,
            transcript: None,
            chapters: Vec::new(),
            transcript_unavailable_reason: Some(REQUEST_LIMIT.to_string()),
            request_limit_reached: Some(true),
            requests_used: Some(budget.used()),
        };
        let text = serde_json::to_string(&out)?;
        structured_result_with_text(&out, Some(text))
    }
}

fn youtube_http_client(
    egress: &Egress,
    cookie_header: Option<&str>,
    max_requests: Option<u32>,
) -> Result<YouTubeClient, ConnectorError> {
    let mut headers = HeaderMap::new();
    if let Some(cookie) = cookie_header {
        headers.insert(
            COOKIE,
            HeaderValue::from_str(cookie).map_err(|_| {
                ConnectorError::InvalidInput("YouTube cookie header is invalid".to_string())
            })?,
        );
    }
    let budget = RequestBudget::new(max_requests);
    let redirect_budget = budget.clone();
    let client = egress.client(move |b| {
        let builder = b
            .user_agent(
                "Mozilla/5.0 (Windows NT 10.0; Win64; x64) \
AppleWebKit/537.36 (KHTML, like Gecko) Chrome/121.0.0.0 Safari/537.36",
            )
            .default_headers(headers.clone())
            .timeout(StdDuration::from_secs(20));
        if redirect_budget.has_limit() {
            let redirect_budget = redirect_budget.clone();
            builder.redirect(reqwest::redirect::Policy::custom(move |attempt| {
                if attempt.previous().len() > 10 {
                    return attempt.error("too many redirects");
                }
                match redirect_budget.try_take() {
                    Ok(()) => attempt.follow(),
                    Err(_) => attempt.error(RequestLimitError),
                }
            }))
        } else {
            builder
        }
    })?;
    Ok(YouTubeClient { client, budget })
}

async fn fetch_youtube_watch_html(
    client: &YouTubeClient,
    origin: &str,
    video_id: &str,
) -> Result<String, WatchHtmlError> {
    let watch_url = format!("{origin}/watch?v={video_id}&hl=en");
    let response = match client.get(watch_url).send().await {
        Ok(resp) => resp,
        Err(SendError::LimitReached) => return Err(WatchHtmlError::LimitReached),
        Err(SendError::Http(err)) => {
            return Err(WatchHtmlError::Connector(ConnectorError::HttpRequest(err)))
        }
    };
    response
        .error_for_status()
        .map_err(|err| WatchHtmlError::Connector(ConnectorError::HttpRequest(err)))?
        .text()
        .await
        .map_err(|err| WatchHtmlError::Connector(ConnectorError::HttpRequest(err)))
}

fn extract_player_response(watch_html: &str) -> Result<Value, ConnectorError> {
    const MARKERS: [&str; 3] = [
        "var ytInitialPlayerResponse = ",
        "ytInitialPlayerResponse = ",
        "window[\"ytInitialPlayerResponse\"] = ",
    ];
    let raw = MARKERS
        .iter()
        .find_map(|marker| extract_json_object_after_marker(watch_html, marker))
        .ok_or_else(|| {
            let code = if is_bot_check(watch_html) {
                BOT_CHECK
            } else {
                "youtube_data_unparsable"
            };
            ConnectorError::Other(format!("{code}: watch page did not contain player JSON"))
        })?;
    serde_json::from_str(raw).map_err(|e| {
        ConnectorError::Other(format!(
            "youtube_data_unparsable: malformed player JSON: {e}"
        ))
    })
}

/// Why a watch page gives no video, as a code and a reason: what the player says, or a bot check
/// in place of the whole page. `None` when the video plays, or the page cannot be read at all.
fn watch_refusal(watch_html: &str, player: Option<&Value>) -> Option<(&'static str, String)> {
    match player {
        Some(player) => playability_problem(player),
        None => is_bot_check(watch_html).then(|| {
            let reason = "YouTube answered a bot check instead of the video page";
            (BOT_CHECK, reason.to_string())
        }),
    }
}

/// Why YouTube will not play a video, as a code and its own wording; `None` when it plays.
/// `video_gone` is only for YouTube saying the video does not exist any more. A private video,
/// a regional block and an age gate are access problems, not deletions.
fn playability_problem(player: &Value) -> Option<(&'static str, String)> {
    let status = player
        .pointer("/playabilityStatus/status")
        .and_then(Value::as_str)
        .unwrap_or("OK");
    if status == "OK" {
        return None;
    }

    let reason = player
        .pointer("/playabilityStatus/reason")
        .and_then(Value::as_str)
        .unwrap_or("YouTube rejected playback");
    let lower = reason.to_ascii_lowercase();
    let code = if is_bot_check(reason) {
        BOT_CHECK
    } else if lower.contains("age") {
        "age_restricted"
    } else if lower.contains("country") || lower.contains("region") || lower.contains("location") {
        "geo_blocked"
    } else if lower.contains("private") {
        "video_private"
    } else if lower.contains("removed")
        || lower.contains("deleted")
        || lower.contains("terminated")
        || lower.contains("no longer available")
        || lower.contains("available anymore")
        || matches!(
            lower.trim().trim_end_matches('.'),
            "video unavailable" | "this video is unavailable"
        )
    {
        "video_gone"
    } else if lower.contains("unavailable") {
        "video_unavailable"
    } else if lower.contains("traffic") || lower.contains("ip address") {
        "ip_blocked"
    } else {
        "video_unplayable"
    };
    Some((code, reason.to_string()))
}

fn classify_player_response(player: &Value, video_id: &str) -> Result<(), ConnectorError> {
    let Some((code, reason)) = playability_problem(player) else {
        return Ok(());
    };
    // The raw output keeps its one code for every unavailable video.
    let code = match code {
        "video_gone" | "video_private" | "geo_blocked" => "video_unavailable",
        other => other,
    };
    Err(ConnectorError::InvalidInput(format!(
        "{code}: YouTube rejected playback for '{video_id}': {reason}"
    )))
}

fn parse_video_details(
    player: &Value,
    expected_video_id: &str,
) -> Result<YouTubeVideoDetails, ConnectorError> {
    let details = player.get("videoDetails").ok_or_else(|| {
        ConnectorError::Other(
            "youtube_data_unparsable: player JSON missing videoDetails".to_string(),
        )
    })?;
    let micro = player
        .pointer("/microformat/playerMicroformatRenderer")
        .unwrap_or(&Value::Null);
    let required = |name: &str| {
        details
            .get(name)
            .and_then(Value::as_str)
            .map(ToString::to_string)
            .ok_or_else(|| {
                ConnectorError::Other(format!(
                    "youtube_data_unparsable: player JSON missing videoDetails.{name}"
                ))
            })
    };
    if details
        .get("videoId")
        .and_then(Value::as_str)
        .is_some_and(|actual| actual != expected_video_id)
    {
        return Err(ConnectorError::Other(
            "youtube_data_unparsable: player JSON videoId did not match the request".to_string(),
        ));
    }

    Ok(YouTubeVideoDetails {
        title: required("title")?,
        description: details
            .get("shortDescription")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string(),
        channel_id: required("channelId")?,
        channel_name: details
            .get("author")
            .and_then(Value::as_str)
            .or_else(|| micro.get("ownerChannelName").and_then(Value::as_str))
            .unwrap_or_default()
            .to_string(),
        publish_date: micro
            .get("publishDate")
            .and_then(Value::as_str)
            .map(ToString::to_string),
        upload_date: micro
            .get("uploadDate")
            .and_then(Value::as_str)
            .map(ToString::to_string),
        duration_seconds: details
            .get("lengthSeconds")
            .and_then(Value::as_str)
            .and_then(|value| value.parse().ok())
            .unwrap_or_default(),
        view_count: details
            .get("viewCount")
            .and_then(Value::as_str)
            .and_then(|value| value.parse().ok())
            .unwrap_or_default(),
        keywords: details
            .get("keywords")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .map(ToString::to_string)
            .collect(),
        is_live_content: details
            .get("isLiveContent")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        chapters: extract_video_chapters(player),
    })
}

/// A real watch page carries chapters in `ytInitialData` (the player bar's markers and the
/// chapters panel), not in the player JSON.
fn watch_page_chapters(watch_html: &str) -> Vec<VideoChapter> {
    ["var ytInitialData = ", "window[\"ytInitialData\"] = "]
        .iter()
        .find_map(|marker| extract_json_object_after_marker(watch_html, marker))
        .and_then(|raw| serde_json::from_str::<Value>(raw).ok())
        .map(|data| extract_video_chapters(&data))
        .unwrap_or_default()
}

fn extract_video_chapters(player: &Value) -> Vec<VideoChapter> {
    fn collect(value: &Value, out: &mut Vec<VideoChapter>) {
        match value {
            Value::Object(map) => {
                if let Some(renderer) = map.get("chapterRenderer") {
                    if let (Some(title), Some(start_time_ms)) = (
                        renderer.get("title").and_then(json_title),
                        renderer.get("timeRangeStartMillis").and_then(Value::as_u64),
                    ) {
                        out.push(VideoChapter {
                            title,
                            start_time: (start_time_ms / 1000).min(i32::MAX as u64) as i32,
                        });
                    }
                }
                for child in map.values() {
                    collect(child, out);
                }
            }
            Value::Array(items) => {
                for child in items {
                    collect(child, out);
                }
            }
            _ => {}
        }
    }

    let mut chapters = Vec::new();
    collect(player, &mut chapters);
    chapters.sort_by_key(|chapter| chapter.start_time);
    chapters.dedup_by_key(|chapter| chapter.start_time);
    chapters
}

const YOUTUBE_ORIGIN: &str = "https://www.youtube.com";

/// The visionOS player, as yt-dlp 2026.12.12 describes it: its caption URLs need no
/// proof-of-origin token. YouTube refuses the call as a bot when it carries no visitor id.
const VISIONOS_VERSION: &str = "1.02";
const VISIONOS_USER_AGENT: &str = "Mozilla/5.0 (Macintosh; Intel Mac OS X 15_7_3) \
AppleWebKit/605.1.15 (KHTML, like Gecko) Version/26.0 Safari/605.1.15";

/// YouTube listed captions and then sent none of their text.
const EMPTY_TRANSCRIPT: &str = "empty_transcript";

/// A video's captions: the watch page's, then the visionOS player's, then yt-dlp's. The page's
/// own caption URLs come back empty without a proof-of-origin token since late 2026.
/// `watch_html` is `None` when `player` is already the visionOS one.
async fn fetch_transcript_with_fallback(
    client: &YouTubeClient,
    egress: &Egress,
    origin: &str,
    player: &Value,
    video_id: &str,
    watch_html: Option<&str>,
) -> Result<TimedTextTranscript, (&'static str, String)> {
    let failure = match fetch_player_captions(
        client, origin, player, video_id, watch_html, false,
    )
    .await
    {
        Ok(transcript) => return Ok(transcript),
        Err(failure) => failure,
    };
    // With a request limit set, the yt-dlp subprocess is disabled because its requests
    // cannot be counted against the shared budget.
    if client.has_limit() {
        return Err(failure);
    }
    match fetch_transcript_via_yt_dlp(client, egress, video_id).await {
        Ok(transcript) => Ok(transcript),
        Err(fallback) => {
            tracing::warn!(error = %fallback, video_id, "Optional yt-dlp fallback failed");
            Err(failure)
        }
    }
}

/// The captions of `player`, then of the visionOS player.
async fn fetch_player_captions(
    client: &YouTubeClient,
    origin: &str,
    player: &Value,
    video_id: &str,
    watch_html: Option<&str>,
    channel_video: bool,
) -> Result<TimedTextTranscript, (&'static str, String)> {
    let primary = match fetch_transcript_from_player(client, player, channel_video).await {
        Ok(transcript) => return Ok(transcript),
        Err(primary) if primary.0 == REQUEST_LIMIT => return Err(primary),
        Err(primary) if channel_video && primary.0 == BOT_CHECK => return Err(primary),
        Err(primary) => primary,
    };
    let Some(watch_html) = watch_html else {
        return Err(primary);
    };
    let second = match fetch_visionos_player(client, origin, watch_html, video_id).await {
        Ok(visionos) => match playability_problem(&visionos) {
            Some((BOT_CHECK, reason)) => Err((BOT_CHECK, reason)),
            _ => fetch_transcript_from_player(client, &visionos, channel_video).await,
        },
        Err(error) => Err(error),
    };
    second.map_err(|second| {
        tracing::warn!(error = %second.1, video_id, "visionOS player captions failed");
        caption_failure(primary, second, channel_video)
    })
}

/// The reason to give when no player's captions could be read: the watch page's, unless it only
/// failed to load them and the second player was refused by the bot check.
fn caption_failure(
    primary: (&'static str, String),
    second: (&'static str, String),
    channel_video: bool,
) -> (&'static str, String) {
    if second.0 == REQUEST_LIMIT {
        return second;
    }
    if second.0 == BOT_CHECK && (channel_video || primary.0 != "transcripts_disabled") {
        second
    } else {
        primary
    }
}

/// The video as the visionOS player gives it, for a watch page that answered a bot check. That
/// player has no dates, so they come from the page when it holds any; otherwise the video has none,
/// and none is made up.
async fn player_behind_bot_check(
    client: &YouTubeClient,
    origin: &str,
    watch_html: &str,
    page_player: Option<&Value>,
    video_id: &str,
) -> Result<Value, (&'static str, String)> {
    let mut player = fetch_visionos_player(client, origin, watch_html, video_id).await?;
    if let Some(problem) = playability_problem(&player) {
        return Err(problem);
    }
    if player.get("microformat").is_none() {
        if let Some(dates) = page_player.and_then(|page| page.get("microformat")) {
            player["microformat"] = dates.clone();
        }
    }
    Ok(player)
}

/// The visitor id YouTube gave this page.
fn page_visitor_id(html: &str) -> Option<String> {
    ["\"VISITOR_DATA\":", "\"visitorData\":"]
        .iter()
        .find_map(|marker| {
            let rest = &html[html.find(marker)? + marker.len()..];
            let id = serde_json::Deserializer::from_str(rest)
                .into_iter::<String>()
                .next()?
                .ok()?;
            (!id.is_empty()).then_some(id)
        })
}

async fn fetch_visionos_player(
    client: &YouTubeClient,
    origin: &str,
    watch_html: &str,
    video_id: &str,
) -> Result<Value, (&'static str, String)> {
    let failed = |error: String| ("upstream_request_failed", error);
    let visitor_id = page_visitor_id(watch_html)
        .ok_or_else(|| failed("the watch page held no visitor id".to_string()))?;
    let response = match client
        .post(format!("{origin}/youtubei/v1/player?prettyPrint=false"))
        .header("user-agent", VISIONOS_USER_AGENT)
        .header("x-goog-visitor-id", visitor_id)
        .header("x-youtube-client-name", "101")
        .header("x-youtube-client-version", VISIONOS_VERSION)
        .header("origin", YOUTUBE_ORIGIN)
        .json(&json!({
            "context": {"client": {
                "clientName": "VISIONOS",
                "clientVersion": VISIONOS_VERSION,
                "deviceMake": "Apple",
                "deviceModel": "RealityDevice17,1",
                "osName": "visionOS",
                "osVersion": "26.5.23O471",
                "userAgent": VISIONOS_USER_AGENT,
                "hl": "en",
            }},
            "videoId": video_id,
        }))
        .send()
        .await
    {
        Ok(resp) => resp.error_for_status().map_err(|e| failed(e.to_string()))?,
        Err(SendError::LimitReached) => {
            return Err((REQUEST_LIMIT, "request limit reached".to_string()))
        }
        Err(SendError::Http(e)) => return Err(failed(e.to_string())),
    };
    response.json().await.map_err(|e| failed(e.to_string()))
}

async fn fetch_transcript_from_player(
    client: &YouTubeClient,
    player: &Value,
    channel_video: bool,
) -> Result<TimedTextTranscript, (&'static str, String)> {
    let tracks = extract_caption_tracks(player).map_err(|error| {
        (
            "transcripts_disabled",
            format!("YouTube player JSON had no caption tracks: {error}"),
        )
    })?;
    let selected = select_preferred_caption_track(&tracks).ok_or_else(|| {
        (
            "transcripts_disabled",
            "No usable caption track found in player JSON".to_string(),
        )
    })?;
    let timedtext_url = force_json3_caption_url(selected.base_url.as_deref().ok_or_else(|| {
        (
            "youtube_data_unparsable",
            "Caption track missing baseUrl".to_string(),
        )
    })?);
    fetch_transcript_from_timedtext_url(client, &timedtext_url, channel_video)
        .await
        .map(|mut transcript| {
            transcript.language_code = selected
                .language_code
                .clone()
                .unwrap_or_else(|| "unknown".to_string());
            transcript.is_generated = selected.kind.as_deref() == Some("asr");
            transcript
        })
}

fn extract_caption_tracks(player: &Value) -> Result<Vec<TimedTextTrack>, ConnectorError> {
    let tracks = player
        .pointer("/captions/playerCaptionsTracklistRenderer/captionTracks")
        .cloned()
        .ok_or_else(|| {
            ConnectorError::Other("YouTube player JSON did not include caption tracks".to_string())
        })?;
    let tracks: Vec<TimedTextTrack> =
        serde_json::from_value(tracks).map_err(|e| ConnectorError::Other(e.to_string()))?;
    if tracks.is_empty() {
        return Err(ConnectorError::Other(
            "YouTube player JSON included an empty caption track list".to_string(),
        ));
    }
    Ok(tracks)
}

async fn fetch_transcript_via_yt_dlp(
    client: &YouTubeClient,
    egress: &Egress,
    video_id: &str,
) -> Result<TimedTextTranscript, ConnectorError> {
    let info = yt_dlp::video_info(egress.proxy_url(), video_id).await?;
    let (timedtext_url, language_code, is_generated) = select_yt_dlp_caption_url(&info)
        .ok_or_else(|| {
            ConnectorError::Other("yt-dlp output did not include usable caption URLs".to_string())
        })?;

    fetch_transcript_from_timedtext_url(client, &timedtext_url, false)
        .await
        .map(|mut transcript| {
            transcript.language_code = language_code
                .strip_suffix("-orig")
                .unwrap_or(&language_code)
                .to_string();
            transcript.is_generated = is_generated;
            transcript
        })
        .map_err(|(code, detail)| ConnectorError::Other(format!("{code}: {detail}")))
}

fn select_preferred_caption_track(tracks: &[TimedTextTrack]) -> Option<&TimedTextTrack> {
    const ENGLISH_CODES: [&str; 5] = ["en", "en-us", "en-gb", "en-in", "en-orig"];

    for generated in [false, true] {
        for preferred in ENGLISH_CODES {
            if let Some(track) = tracks.iter().find(|track| {
                (track.kind.as_deref() == Some("asr")) == generated
                    && track
                        .language_code
                        .as_deref()
                        .is_some_and(|code| code.eq_ignore_ascii_case(preferred))
            }) {
                return Some(track);
            }
        }
    }

    if let Some(track) = tracks.iter().find(|track| {
        track
            .language_code
            .as_deref()
            .map(|code| code.to_ascii_lowercase().starts_with("en"))
            .unwrap_or(false)
    }) {
        return Some(track);
    }

    tracks.first()
}

fn force_json3_caption_url(base_url: &str) -> String {
    if let Ok(mut parsed) = Url::parse(base_url) {
        let mut pairs: Vec<(String, String)> = parsed.query_pairs().into_owned().collect();
        let mut has_fmt = false;
        for (key, value) in &mut pairs {
            if key == "fmt" {
                *value = "json3".to_string();
                has_fmt = true;
            }
        }
        if !has_fmt {
            pairs.push(("fmt".to_string(), "json3".to_string()));
        }

        let query = form_urlencoded::Serializer::new(String::new())
            .extend_pairs(
                pairs
                    .iter()
                    .map(|(key, value)| (key.as_str(), value.as_str())),
            )
            .finish();
        parsed.set_query(Some(&query));
        parsed.to_string()
    } else if base_url.contains('?') {
        format!("{base_url}&fmt=json3")
    } else {
        format!("{base_url}?fmt=json3")
    }
}

fn select_yt_dlp_caption_url(info: &Value) -> Option<(String, String, bool)> {
    const ENGLISH_CODES: [&str; 5] = ["en", "en-us", "en-gb", "en-in", "en-orig"];

    let automatic = info.get("automatic_captions").and_then(|v| v.as_object());
    let subtitles = info.get("subtitles").and_then(|v| v.as_object());

    // Match the native path: manual English before generated English.
    // Auto-generated endpoints can be rate-limited while manual captions still work.
    for (tracks, generated) in [(subtitles, false), (automatic, true)] {
        // yt-dlp's `en` can be an auto-translation of another language.
        // `en-orig` is the original English track and avoids translation rate limits.
        for preferred in if generated {
            ["en-orig", "en", "en-us", "en-gb", "en-in"]
        } else {
            ENGLISH_CODES
        } {
            if let Some(selected) =
                tracks.and_then(|m| select_track_url_for_lang(m, preferred, generated))
            {
                return Some(selected);
            }
        }
        if let Some(selected) = tracks.and_then(|m| {
            m.iter()
                .filter(|(language_code, _)| language_code.to_ascii_lowercase().starts_with("en-"))
                .find_map(|(language_code, tracks)| {
                    select_track_url(tracks).map(|url| (url, language_code.clone(), generated))
                })
        }) {
            return Some(selected);
        }
    }

    subtitles
        .and_then(|m| select_any_track_url(m, false))
        .or_else(|| automatic.and_then(|m| select_any_track_url(m, true)))
}

fn select_track_url_for_lang(
    tracks_by_lang: &serde_json::Map<String, Value>,
    lang: &str,
    generated: bool,
) -> Option<(String, String, bool)> {
    tracks_by_lang.iter().find_map(|(language_code, tracks)| {
        if !language_code.eq_ignore_ascii_case(lang) {
            return None;
        }
        select_track_url(tracks).map(|url| (url, language_code.clone(), generated))
    })
}

fn select_any_track_url(
    tracks_by_lang: &serde_json::Map<String, Value>,
    generated: bool,
) -> Option<(String, String, bool)> {
    tracks_by_lang.iter().find_map(|(language_code, tracks)| {
        select_track_url(tracks).map(|url| (url, language_code.clone(), generated))
    })
}

fn select_track_url(tracks: &Value) -> Option<String> {
    let entries = tracks.as_array()?;
    for entry in entries {
        let ext = entry
            .get("ext")
            .and_then(|v| v.as_str())
            .unwrap_or_default();
        if ext.eq_ignore_ascii_case("json3") {
            if let Some(url) = entry
                .get("url")
                .and_then(Value::as_str)
                .filter(|url| !url.is_empty())
            {
                return Some(url.to_string());
            }
        }
    }
    None
}

async fn fetch_transcript_from_timedtext_url(
    client: &YouTubeClient,
    timedtext_url: &str,
    channel_video: bool,
) -> Result<TimedTextTranscript, (&'static str, String)> {
    let failed = |error: String| ("upstream_request_failed", error);
    let empty = || {
        let detail = "YouTube answered the caption request without any text";
        (EMPTY_TRANSCRIPT, detail.to_string())
    };
    let response = match client.get(timedtext_url).send().await {
        Ok(resp) => resp.error_for_status().map_err(|e| failed(e.to_string()))?,
        Err(SendError::LimitReached) => {
            return Err((REQUEST_LIMIT, "request limit reached".to_string()))
        }
        Err(SendError::Http(e)) => return Err(failed(e.to_string())),
    };
    let body = response.text().await.map_err(|e| failed(e.to_string()))?;
    if body.trim().is_empty() {
        return Err(empty());
    }
    if channel_video && !body.trim_start().starts_with('{') && is_bot_check(&body) {
        return Err((BOT_CHECK, "YouTube refused the caption request".into()));
    }
    let json3: Value = serde_json::from_str(&body).map_err(|e| failed(e.to_string()))?;
    parse_json3_transcript(&json3).ok_or_else(empty)
}

fn parse_json3_transcript(json3: &Value) -> Option<TimedTextTranscript> {
    let events = json3.get("events")?.as_array()?;
    let mut segments = Vec::new();

    for event in events {
        let Some(segs) = event.get("segs").and_then(|v| v.as_array()) else {
            continue;
        };

        let mut chunk = String::new();
        for seg in segs {
            if let Some(text) = seg.get("utf8").and_then(|v| v.as_str()) {
                chunk.push_str(text);
            }
        }

        let normalized = clean_html_entities(&chunk.replace('\n', " "));
        let normalized = normalize_ws(&normalized);
        if normalized.is_empty() {
            continue;
        }

        if segments
            .last()
            .is_some_and(|segment: &TimedTextSegment| segment.text == normalized)
        {
            continue;
        }
        segments.push(TimedTextSegment {
            text: normalized,
            start_ms: event
                .get("tStartMs")
                .and_then(Value::as_u64)
                .unwrap_or_default(),
            duration_ms: event
                .get("dDurationMs")
                .and_then(Value::as_u64)
                .unwrap_or_default(),
        });
    }

    if segments.is_empty() {
        None
    } else {
        Some(TimedTextTranscript {
            text: segments
                .iter()
                .map(|segment| segment.text.as_str())
                .collect::<Vec<_>>()
                .join(" "),
            language_code: "unknown".to_string(),
            is_generated: false,
            segments,
        })
    }
}

fn parse_rfc3339(s: &str) -> Option<DateTime<Utc>> {
    chrono::DateTime::parse_from_rfc3339(s)
        .ok()
        .map(|dt| dt.with_timezone(&Utc))
}

fn listed_video_published_at(video: &ListedVideo) -> Option<DateTime<Utc>> {
    video
        .published_at
        .as_deref()
        .and_then(parse_video_date)
        .as_deref()
        .and_then(parse_rfc3339)
}

fn parse_video_date(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }

    if let Some(dt) = parse_rfc3339(trimmed) {
        return Some(dt.to_rfc3339());
    }

    if let Ok(date) = NaiveDate::parse_from_str(trimmed, "%Y-%m-%d") {
        let midnight = date.and_hms_opt(0, 0, 0)?;
        return Some(Utc.from_utc_datetime(&midnight).to_rfc3339());
    }

    parse_uploaded_timestamp(trimmed).map(|dt| dt.to_rfc3339())
}

fn normalize_ws(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn string_tokens(s: &str) -> Vec<String> {
    normalize_ws(&s.to_lowercase())
        .split_whitespace()
        .map(|t| t.trim_matches(|c: char| !c.is_alphanumeric()).to_string())
        .filter(|t| !t.is_empty())
        .collect()
}

fn token_overlap_score(query: &str, title: &str) -> f64 {
    let q = string_tokens(query);
    let t = string_tokens(title);
    if q.is_empty() || t.is_empty() {
        return 0.0;
    }
    let mut overlap = 0usize;
    for qt in &q {
        if t.iter().any(|tt| tt == qt) {
            overlap += 1;
        }
    }
    overlap as f64 / (q.len() as f64)
}

fn score_channel_candidate(
    query: &str,
    title: &str,
    verified: bool,
    subscribers: u64,
    prefer_verified: bool,
) -> f64 {
    let overlap = token_overlap_score(query, title);
    let mut score = overlap * 10.0;
    if prefer_verified && verified {
        score += 3.0;
    }
    // Subscribers saturate quickly; use log scale.
    let subs = (subscribers as f64).max(1.0);
    score += subs.log10().min(8.0);
    score
}

fn group_timedtext_by_chapters(
    chapters: &[VideoChapter],
    segments: &[TimedTextSegment],
) -> Vec<ChapterContent> {
    chapters
        .iter()
        .enumerate()
        .map(|(i, chapter)| {
            let next_start_time = chapters
                .get(i + 1)
                .map(|next| next.start_time)
                .unwrap_or(i32::MAX);

            let content = segments
                .iter()
                .filter(|segment| {
                    let start = (segment.start_ms / 1000).min(i32::MAX as u64) as i32;
                    start >= chapter.start_time && start < next_start_time
                })
                .map(|segment| segment.text.as_str())
                .collect::<Vec<_>>()
                .join(" ");

            ChapterContent {
                heading: chapter.title.clone(),
                start_time: chapter.start_time,
                content,
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn player_fixture() -> Value {
        json!({
            "playabilityStatus": { "status": "OK" },
            "videoDetails": {
                "videoId": "fixture123",
                "title": "Fixture title",
                "shortDescription": "Fixture description",
                "channelId": "UCfixture",
                "author": "Fixture channel",
                "lengthSeconds": "120",
                "viewCount": "42",
                "keywords": ["one", "two"],
                "isLiveContent": false
            },
            "microformat": {
                "playerMicroformatRenderer": {
                    "publishDate": "2026-01-02",
                    "uploadDate": "2026-01-01"
                }
            },
            "captions": {
                "playerCaptionsTracklistRenderer": {
                    "captionTracks": [
                        { "baseUrl": "https://example.test/asr", "languageCode": "en", "kind": "asr" },
                        { "baseUrl": "https://example.test/manual", "languageCode": "en" },
                        { "baseUrl": "https://example.test/es", "languageCode": "es" }
                    ]
                }
            },
            "playerOverlays": {
                "chapters": [
                    { "chapterRenderer": { "title": { "simpleText": "Intro" }, "timeRangeStartMillis": 0 } },
                    { "chapterRenderer": { "title": { "simpleText": "Body" }, "timeRangeStartMillis": 60000 } }
                ]
            }
        })
    }

    #[test]
    fn extracts_watch_page_player_json_metadata_and_chapters() {
        let player = player_fixture();
        let html = format!("<script>var ytInitialPlayerResponse = {player};</script>");
        let extracted = extract_player_response(&html).expect("player response");
        let details = parse_video_details(&extracted, "fixture123").expect("video details");

        assert_eq!(details.title, "Fixture title");
        assert_eq!(details.description, "Fixture description");
        assert_eq!(details.channel_id, "UCfixture");
        assert_eq!(details.channel_name, "Fixture channel");
        assert_eq!(details.publish_date.as_deref(), Some("2026-01-02"));
        assert_eq!(details.duration_seconds, 120);
        assert_eq!(details.view_count, 42);
        assert_eq!(details.chapters.len(), 2);
        assert_eq!(details.chapters[1].start_time, 60);
    }

    #[test]
    fn chapters_come_from_the_watch_page_initial_data() {
        let data = json!({"playerOverlays": {"playerOverlayRenderer": {"decoratedPlayerBarRenderer": {
        "decoratedPlayerBarRenderer": {"playerBar": {"multiMarkersPlayerBarRenderer": {
            "markersMap": [{"value": {"chapters": [
                {"chapterRenderer": {"title": {"simpleText": "Intro"}, "timeRangeStartMillis": 0}},
                {"chapterRenderer": {"title": {"simpleText": "Shear"}, "timeRangeStartMillis": 95000}}
            ]}}]}}}}}}});
        let html = format!(
            "<script>var ytInitialPlayerResponse = {{}};</script><script>var ytInitialData = {data};</script>"
        );
        let chapters = watch_page_chapters(&html);
        assert_eq!(chapters.len(), 2);
        assert_eq!(chapters[1].title, "Shear");
        assert_eq!(chapters[1].start_time, 95);
        assert!(
            watch_page_chapters("<script>var ytInitialPlayerResponse = {};</script>").is_empty()
        );
    }

    #[test]
    fn caption_selection_prefers_manual_english_then_generated_then_fallback() {
        let tracks = extract_caption_tracks(&player_fixture()).expect("tracks");
        assert_eq!(
            select_preferred_caption_track(&tracks).and_then(|track| track.base_url.as_deref()),
            Some("https://example.test/manual")
        );

        let generated = vec![TimedTextTrack {
            base_url: Some("generated".to_string()),
            language_code: Some("en".to_string()),
            kind: Some("asr".to_string()),
        }];
        assert_eq!(
            select_preferred_caption_track(&generated).and_then(|track| track.base_url.as_deref()),
            Some("generated")
        );

        let alternate = vec![TimedTextTrack {
            base_url: Some("spanish".to_string()),
            language_code: Some("es".to_string()),
            kind: None,
        }];
        assert_eq!(
            select_preferred_caption_track(&alternate)
                .and_then(|track| track.language_code.as_deref()),
            Some("es")
        );
    }

    #[test]
    fn parses_json3_timing_and_groups_transcript_by_chapters() {
        let transcript = parse_json3_transcript(&json!({
            "events": [
                { "tStartMs": 0, "dDurationMs": 1200, "segs": [{ "utf8": "Hello &amp; " }, { "utf8": "welcome" }] },
                { "tStartMs": 61000, "dDurationMs": 900, "segs": [{ "utf8": "Main point" }] }
            ]
        }))
        .expect("json3 transcript");
        assert_eq!(transcript.text, "Hello & welcome Main point");
        assert_eq!(transcript.segments[1].start_ms, 61_000);

        let chapters = group_timedtext_by_chapters(
            &[
                VideoChapter {
                    title: "Intro".to_string(),
                    start_time: 0,
                },
                VideoChapter {
                    title: "Body".to_string(),
                    start_time: 60,
                },
            ],
            &transcript.segments,
        );
        assert_eq!(chapters[0].content, "Hello & welcome");
        assert_eq!(chapters[1].content, "Main point");
    }

    #[test]
    fn yt_dlp_caption_selection_prefers_manual_english_and_requires_json3() {
        let manual = json!([{ "ext": "json3", "url": "https://example.test/manual" }]);
        let generated = json!([{ "ext": "json3", "url": "https://example.test/generated" }]);
        let unsupported = json!([
            { "ext": "vtt", "url": "https://example.test/manual.vtt" },
            { "ext": "json3", "url": "" }
        ]);

        for language in ["en", "en-US", "en-AU"] {
            let info = json!({
                "subtitles": { language: manual.clone() },
                "automatic_captions": { "en": generated.clone() }
            });
            assert_eq!(
                select_yt_dlp_caption_url(&info),
                Some((
                    "https://example.test/manual".to_string(),
                    language.to_string(),
                    false
                ))
            );
        }

        let info = json!({
            "subtitles": { "en": unsupported.clone(), "es": manual.clone() },
            "automatic_captions": { "en": generated.clone() }
        });
        assert_eq!(
            select_yt_dlp_caption_url(&info),
            Some((
                "https://example.test/generated".to_string(),
                "en".to_string(),
                true
            ))
        );
        let info = json!({
            "automatic_captions": {
                "en": [{ "ext": "json3", "url": "https://example.test/captions?lang=ar&tlang=en" }],
                "en-orig": [{ "ext": "json3", "url": "https://example.test/captions?lang=en" }]
            }
        });
        assert_eq!(
            select_yt_dlp_caption_url(&info),
            Some((
                "https://example.test/captions?lang=en".to_string(),
                "en-orig".to_string(),
                true
            ))
        );
        assert_eq!(
            select_yt_dlp_caption_url(&json!({ "subtitles": { "es": manual } })),
            Some((
                "https://example.test/manual".to_string(),
                "es".to_string(),
                false
            ))
        );
        assert!(select_yt_dlp_caption_url(&json!({
            "subtitles": { "en": unsupported }, "automatic_captions": {}
        }))
        .is_none());
    }

    #[tokio::test]
    async fn captions_disabled_has_stable_reason_without_network() {
        let mut player = player_fixture();
        player.as_object_mut().unwrap().remove("captions");
        let client = youtube_http_client(&Egress::default(), None, None).unwrap();
        let error = fetch_transcript_from_player(&client, &player, false)
            .await
            .expect_err("captions disabled");
        assert_eq!(error.0, "transcripts_disabled");
    }

    #[test]
    fn malformed_missing_and_unavailable_player_responses_are_classified() {
        assert!(extract_player_response("<html></html>")
            .unwrap_err()
            .to_string()
            .contains("youtube_data_unparsable"));
        assert!(parse_video_details(&json!({}), "fixture123")
            .unwrap_err()
            .to_string()
            .contains("youtube_data_unparsable"));

        for (reason, code) in [
            ("Sign in to confirm your age", "age_restricted"),
            ("This video is unavailable", "video_unavailable"),
        ] {
            let player = json!({ "playabilityStatus": { "status": "ERROR", "reason": reason } });
            assert!(classify_player_response(&player, "fixture123")
                .unwrap_err()
                .to_string()
                .contains(code));
        }
    }

    #[test]
    fn concise_detailed_and_item_transcript_shapes_are_valid() {
        let concise = serde_json::to_value(YouTubeContentConcise {
            title: "Fixture title".to_string(),
            transcript: Some("Hello".to_string()),
            chapters: Vec::new(),
            transcript_unavailable_reason: None,
            request_limit_reached: None,
            requests_used: None,
        })
        .unwrap();
        assert_eq!(concise["title"], "Fixture title");
        assert_eq!(concise["transcript"], "Hello");

        let detailed = serde_json::to_value(YouTubeContent {
            id: "fixture123".to_string(),
            title: "Fixture title".to_string(),
            description: "Fixture description".to_string(),
            transcript: Some("Hello".to_string()),
            chapters: Vec::new(),
            transcript_unavailable_reason: None,
            request_limit_reached: None,
            requests_used: None,
        })
        .unwrap();
        assert_eq!(detailed["id"], "fixture123");
        assert_eq!(detailed["description"], "Fixture description");

        let blocks = item_v2::transcript_blocks(
            &[TimedTextSegment {
                text: "Hello".to_string(),
                start_ms: 100,
                duration_ms: 900,
            }],
            &[],
        );
        assert_eq!(blocks[0].kind, "transcript");
        assert_eq!(
            blocks[0].at,
            Some(crate::item::At::Time {
                start_ms: 100,
                end_ms: 1000
            })
        );
    }

    #[test]
    fn parses_lightweight_search_renderers() {
        let root = json!({
            "contents": [
                { "videoRenderer": {
                    "videoId": "video123", "title": { "simpleText": "Video" },
                    "lengthText": { "simpleText": "1:02" },
                    "viewCountText": { "simpleText": "1.2K views" },
                    "ownerText": { "simpleText": "Channel" }
                } },
                { "channelRenderer": {
                    "channelId": "UCchannel", "title": { "simpleText": "Channel" },
                    "subscriberCountText": { "simpleText": "2.5M subscribers" }
                } }
            ]
        });
        let mut results = Vec::new();
        collect_search_results(&root, SearchCategory::All, 10, &mut results);
        assert_eq!(results.len(), 2);
        assert!(
            matches!(&results[0], SearchResultItem::Video(video) if video.duration_seconds == 62 && video.views == 1_200)
        );
        assert!(
            matches!(&results[1], SearchResultItem::Channel(channel) if channel.subscribers == 2_500_000)
        );
    }

    #[test]
    fn extract_json_object_after_marker_handles_nested_json() {
        let html = r#"<script>var ytInitialData = {"a":{"b":"brace } here","c":"quoted \"text\"","d":[{"x":1}]}};</script>"#;

        let extracted = extract_json_object_after_marker(html, "var ytInitialData = ");

        assert_eq!(
            extracted,
            Some(r#"{"a":{"b":"brace } here","c":"quoted \"text\"","d":[{"x":1}]}}"#)
        );
    }

    #[test]
    fn parse_channel_videos_from_page_extracts_video_entries() {
        let html = r#"
        <html>
        <script>
        var ytInitialData = {
          "metadata": {
            "channelMetadataRenderer": {
              "title": "Latent Space"
            }
          },
          "contents": {
            "twoColumnBrowseResultsRenderer": {
              "tabs": [
                {
                  "tabRenderer": {
                    "title": "Home",
                    "selected": true,
                    "content": {
                      "richGridRenderer": {
                        "contents": []
                      }
                    }
                  }
                },
                {
                  "tabRenderer": {
                    "title": "Videos",
                    "selected": false,
                    "content": {
                      "richGridRenderer": {
                        "contents": [
                          {
                            "richItemRenderer": {
                              "content": {
                                "videoRenderer": {
                                  "videoId": "abc123",
                                  "title": {
                                    "runs": [
                                      {
                                        "text": "Newest episode"
                                      }
                                    ]
                                  },
                                  "publishedTimeText": {
                                    "simpleText": "15 hours ago"
                                  }
                                }
                              }
                            }
                          },
                          {
                            "richItemRenderer": {
                              "content": {
                                "videoRenderer": {
                                  "videoId": "def456",
                                  "title": {
                                    "simpleText": "Second episode"
                                  },
                                  "publishedTimeText": {
                                    "simpleText": "2 days ago"
                                  },
                                  "ownerText": {
                                    "runs": [
                                      {
                                        "text": "Guest Channel"
                                      }
                                    ]
                                  }
                                }
                              }
                            }
                          }
                        ]
                      }
                    }
                  }
                }
              ]
            }
          }
        };
        </script>
        </html>
        "#;

        let videos = parse_channel_videos_from_page(html).expect("channel page videos");

        assert_eq!(videos.len(), 2);
        assert_eq!(videos[0].id, "abc123");
        assert_eq!(videos[0].title, "Newest episode");
        assert_eq!(videos[0].channel_title.as_deref(), Some("Latent Space"));
        assert_eq!(videos[1].channel_title.as_deref(), Some("Guest Channel"));
        assert!(listed_video_published_at(&videos[0]).is_some());
    }

    #[test]
    fn parse_channel_videos_from_page_extracts_lockup_view_models() {
        let html = r#"
        <html>
        <script>
        var ytInitialData = {
          "metadata": {
            "channelMetadataRenderer": {
              "title": "Synthet"
            }
          },
          "contents": {
            "twoColumnBrowseResultsRenderer": {
              "tabs": [
                {
                  "tabRenderer": {
                    "title": "Videos",
                    "selected": true,
                    "content": {
                      "richGridRenderer": {
                        "contents": [
                          {
                            "richItemRenderer": {
                              "content": {
                                "lockupViewModel": {
                                  "contentId": "Bkt6-iCbI0o",
                                  "contentType": "LOCKUP_CONTENT_TYPE_VIDEO",
                                  "metadata": {
                                    "lockupMetadataViewModel": {
                                      "title": {
                                        "content": "the history of iconic sounds"
                                      },
                                      "metadata": {
                                        "contentMetadataViewModel": {
                                          "metadataRows": [
                                            {
                                              "metadataParts": [
                                                {
                                                  "text": {
                                                    "content": "1.6M views"
                                                  }
                                                },
                                                {
                                                  "text": {
                                                    "content": "13 days ago"
                                                  }
                                                }
                                              ]
                                            }
                                          ]
                                        }
                                      }
                                    }
                                  },
                                  "rendererContext": {
                                    "commandContext": {
                                      "onTap": {
                                        "innertubeCommand": {
                                          "watchEndpoint": {
                                            "videoId": "Bkt6-iCbI0o"
                                          }
                                        }
                                      }
                                    }
                                  }
                                }
                              }
                            }
                          }
                        ]
                      }
                    }
                  }
                }
              ]
            }
          }
        };
        </script>
        </html>
        "#;

        let videos = parse_channel_videos_from_page(html).expect("channel lockup videos");

        assert_eq!(videos.len(), 1);
        assert_eq!(videos[0].id, "Bkt6-iCbI0o");
        assert_eq!(videos[0].title, "the history of iconic sounds");
        assert_eq!(videos[0].channel_title.as_deref(), Some("Synthet"));
        assert!(listed_video_published_at(&videos[0]).is_some());
    }

    #[test]
    fn get_identifier_routes_playlist_and_channel_enumeration_inputs() {
        assert_eq!(
            classify_get_identifier("PLVeoizpP6tgCPDmPf2O8F1di6-5NxFLOY"),
            YouTubeGetTarget::Playlist("PLVeoizpP6tgCPDmPf2O8F1di6-5NxFLOY".to_string())
        );
        assert_eq!(
            classify_get_identifier(
                "https://www.youtube.com/playlist?list=PLVeoizpP6tgCPDmPf2O8F1di6-5NxFLOY"
            ),
            YouTubeGetTarget::Playlist(
                "https://www.youtube.com/playlist?list=PLVeoizpP6tgCPDmPf2O8F1di6-5NxFLOY"
                    .to_string()
            )
        );
        assert_eq!(
            classify_get_identifier("@synthet7"),
            YouTubeGetTarget::Channel("@synthet7".to_string())
        );
        assert_eq!(
            classify_get_identifier("https://www.youtube.com/@synthet7/videos"),
            YouTubeGetTarget::Channel("https://www.youtube.com/@synthet7/videos".to_string())
        );
        assert_eq!(
            classify_get_identifier(
                "https://www.youtube.com/watch?v=dQw4w9WgXcQ&list=PL1234567890"
            ),
            YouTubeGetTarget::Video("dQw4w9WgXcQ".to_string())
        );
    }

    #[test]
    fn list_source_infers_playlist_when_source_is_omitted() {
        let input = ListVideosInput {
            source: ListSource::Channel,
            channel: None,
            playlist: Some("PLVeoizpP6tgCPDmPf2O8F1di6-5NxFLOY".to_string()),
            limit: None,
            page_size: None,
            cursor: None,
            published_after: None,
            published_within_days: None,
            output_format: OutputFormat::Raw,
            max_requests: None,
        };

        assert_eq!(effective_list_source(&input).unwrap(), ListSource::Playlist);
    }

    #[test]
    fn finalize_list_entries_adds_indexes_and_playlist_metadata() {
        let mut videos = vec![
            ListedVideo {
                index: 0,
                id: "abc123xyz00".to_string(),
                title: "First".to_string(),
                url: "https://www.youtube.com/watch?v=abc123xyz00".to_string(),
                published_at: None,
                published_label: None,
                channel: None,
                channel_title: Some("Creator".to_string()),
                channel_id: Some("UCcreator".to_string()),
                playlist_id: None,
                playlist_title: None,
            },
            ListedVideo {
                index: 0,
                id: "def456xyz00".to_string(),
                title: "Second".to_string(),
                url: "https://www.youtube.com/watch?v=def456xyz00".to_string(),
                published_at: None,
                published_label: None,
                channel: Some("Creator".to_string()),
                channel_title: Some("Creator".to_string()),
                channel_id: None,
                playlist_id: None,
                playlist_title: None,
            },
        ];

        finalize_list_entries(
            &mut videos,
            ListSource::Playlist,
            None,
            Some("PLtest"),
            Some("Playlist title"),
        );

        assert_eq!(videos[0].index, 1);
        assert_eq!(videos[1].index, 2);
        assert_eq!(videos[0].channel.as_deref(), Some("Creator"));
        assert_eq!(videos[0].playlist_id.as_deref(), Some("PLtest"));
        assert_eq!(videos[1].playlist_title.as_deref(), Some("Playlist title"));
    }

    #[test]
    fn parse_playlist_initial_page_extracts_videos_config_and_continuation() {
        let html = r#"
        <html>
        <script>
        ytcfg.set({
          "INNERTUBE_API_KEY": "test-key",
          "INNERTUBE_CLIENT_VERSION": "2.20260114.08.00",
          "INNERTUBE_CONTEXT_CLIENT_NAME": 1,
          "VISITOR_DATA": "visitor",
          "INNERTUBE_CONTEXT": {
            "client": {
              "clientName": "WEB",
              "clientVersion": "2.20260114.08.00"
            }
          }
        });
        </script>
        <script>
        var ytInitialData = {
          "metadata": {
            "playlistMetadataRenderer": {
              "title": "Playlist title"
            }
          },
          "contents": {
            "twoColumnBrowseResultsRenderer": {
              "tabs": [
                {
                  "tabRenderer": {
                    "selected": true,
                    "content": {
                      "sectionListRenderer": {
                        "contents": [
                          {
                            "itemSectionRenderer": {
                              "contents": [
                                {
                                  "playlistVideoListRenderer": {
                                    "contents": [
                                      {
                                        "playlistVideoRenderer": {
                                          "videoId": "abc123xyz00",
                                          "title": {
                                            "runs": [
                                              {
                                                "text": "Playlist video"
                                              }
                                            ]
                                          },
                                          "shortBylineText": {
                                            "runs": [
                                              {
                                                "text": "Creator"
                                              }
                                            ]
                                          }
                                        }
                                      },
                                      {
                                        "continuationItemRenderer": {
                                          "continuationEndpoint": {
                                            "continuationCommand": {
                                              "token": "next-token"
                                            }
                                          }
                                        }
                                      }
                                    ]
                                  }
                                }
                              ]
                            }
                          }
                        ]
                      }
                    }
                  }
                }
              ]
            }
          }
        };
        </script>
        </html>
        "#;

        let initial =
            parse_youtube_list_initial_page(html, ListSource::Playlist).expect("playlist page");
        let mut seen_ids = HashSet::new();
        let mut videos = Vec::new();

        let hit_cutoff = append_videos_from_value(
            &initial.root,
            ListSource::Playlist,
            None,
            None,
            None,
            &mut seen_ids,
            &mut videos,
        );

        assert!(!hit_cutoff);
        assert_eq!(initial.config.api_key, "test-key");
        assert_eq!(initial.config.client_name, "1");
        assert_eq!(initial.list_title.as_deref(), Some("Playlist title"));
        assert_eq!(videos.len(), 1);
        assert_eq!(videos[0].id, "abc123xyz00");
        assert_eq!(videos[0].title, "Playlist video");
        assert_eq!(videos[0].channel_title.as_deref(), Some("Creator"));
        assert_eq!(
            extract_continuation_token(&initial.root).as_deref(),
            Some("next-token")
        );
    }

    #[test]
    fn playlist_entries_rendered_as_video_lockups_are_listed() {
        let page = json!({
            "itemSectionRenderer": {
                "contents": [
                    {
                        "lockupViewModel": {
                            "contentId": "fNk_zzaMoSs",
                            "contentType": "LOCKUP_CONTENT_TYPE_VIDEO",
                            "metadata": {
                                "lockupMetadataViewModel": {
                                    "title": {"content": "Vectors | Chapter 1"}
                                }
                            }
                        }
                    },
                    {
                        "lockupViewModel": {
                            "contentId": "PLother",
                            "contentType": "LOCKUP_CONTENT_TYPE_PLAYLIST",
                            "metadata": {
                                "lockupMetadataViewModel": {"title": {"content": "Another playlist"}}
                            }
                        }
                    }
                ]
            }
        });
        let mut seen_ids = HashSet::new();
        let mut videos = Vec::new();

        append_videos_from_value(
            &page,
            ListSource::Playlist,
            None,
            None,
            None,
            &mut seen_ids,
            &mut videos,
        );

        assert_eq!(videos.len(), 1);
        assert_eq!(videos[0].id, "fNk_zzaMoSs");
        assert_eq!(videos[0].title, "Vectors | Chapter 1");
    }

    #[test]
    fn continuation_response_extracts_playlist_items_and_next_token() {
        let response = json!({
            "onResponseReceivedActions": [
                {
                    "appendContinuationItemsAction": {
                        "continuationItems": [
                            {
                                "playlistVideoRenderer": {
                                    "videoId": "def456xyz00",
                                    "title": {
                                        "simpleText": "Second page video"
                                    },
                                    "shortBylineText": {
                                        "runs": [
                                            {
                                                "text": "Second Creator"
                                            }
                                        ]
                                    }
                                }
                            },
                            {
                                "continuationItemRenderer": {
                                    "continuationEndpoint": {
                                        "continuationCommand": {
                                            "token": "third-page"
                                        }
                                    }
                                }
                            }
                        ]
                    }
                }
            ]
        });
        let mut seen_ids = HashSet::new();
        let mut videos = Vec::new();

        let hit_cutoff = append_videos_from_value(
            &response,
            ListSource::Playlist,
            None,
            None,
            None,
            &mut seen_ids,
            &mut videos,
        );

        assert!(!hit_cutoff);
        assert_eq!(videos.len(), 1);
        assert_eq!(videos[0].id, "def456xyz00");
        assert_eq!(
            extract_continuation_token(&response).as_deref(),
            Some("third-page")
        );
    }

    // ---- Paged listing (TAC-T-0002) ----

    use crate::item::{
        items_page_from_value, ItemsPage, Listing, StopReason, Walk, WalkEnd, WalkStep,
    };
    use std::cell::RefCell;
    use std::collections::HashMap;

    fn native_page(ids: &[&str], next: Option<&str>) -> Value {
        let mut items: Vec<Value> = ids
            .iter()
            .map(|id| {
                json!({"playlistVideoRenderer": {
                    "videoId": id,
                    "title": {"simpleText": format!("Video {id}")},
                    "shortBylineText": {"runs": [{"text": "Creator"}]}
                }})
            })
            .collect();
        if let Some(token) = next {
            items.push(
                json!({"continuationItemRenderer": {"continuationEndpoint": {
                    "continuationCommand": {"token": token}
                }}}),
            );
        }
        json!({"onResponseReceivedActions": [{"appendContinuationItemsAction": {
            "continuationItems": items
        }}]})
    }

    /// A recorded playlist: its first page and the page each continuation token answers.
    struct RecordedPages {
        first: Value,
        next: HashMap<String, Result<Value, GetError>>,
        fetched: RefCell<Vec<String>>,
    }

    impl RecordedPages {
        fn new(first: Value, next: Vec<(&str, Result<Value, GetError>)>) -> Self {
            Self {
                first,
                next: next
                    .into_iter()
                    .map(|(token, page)| (token.to_string(), page))
                    .collect(),
                fetched: RefCell::new(Vec::new()),
            }
        }

        /// Five videos over three native pages of 2, 2 and 1.
        fn five() -> Self {
            Self::new(
                native_page(&["v1", "v2"], Some("t2")),
                vec![
                    ("t2", Ok(native_page(&["v3", "v4"], Some("t3")))),
                    ("t3", Ok(native_page(&["v5"], None))),
                ],
            )
        }
    }

    impl ListPages for RecordedPages {
        async fn initial(&self) -> Result<YouTubeListInitialPage, ListEnd> {
            Ok(YouTubeListInitialPage {
                config: YouTubeInnertubeConfig {
                    api_key: "key".into(),
                    context: json!({}),
                    client_name: "1".into(),
                    client_version: "2".into(),
                    visitor_data: None,
                    user_agent: "test".into(),
                },
                root: self.first.clone(),
                fallback_channel_title: None,
                list_title: Some("Recorded playlist".into()),
            })
        }

        async fn continuation(
            &self,
            _config: &YouTubeInnertubeConfig,
            token: &str,
        ) -> Result<Value, ListEnd> {
            self.fetched.borrow_mut().push(token.to_string());
            self.next
                .get(token)
                .cloned()
                .unwrap_or_else(|| panic!("no recorded page for {token}"))
                .map_err(ListEnd::Error)
        }
    }

    const SCOPE: &str = "playlist:PLrecorded";

    async fn one_call(
        pages: &RecordedPages,
        cursor: Option<&str>,
        page_size: Option<usize>,
        limit: Option<u64>,
    ) -> ItemsPage {
        let request = ListRequest {
            source: ListSource::Playlist,
            scope: SCOPE,
            cursor,
            page_size,
            limit,
            published_after: None,
        };
        let listed = list_page(pages, &request).await.expect("list call");
        let out = ListVideosOutput {
            entries: listed.videos,
            source: ListSource::Playlist,
            channel_id: None,
            channel_title: None,
            playlist_id: Some("PLrecorded".into()),
            playlist_title: listed.title,
            stop_reason: None,
            next_cursor: None,
            request_limit_reached: None,
            requests_used: None,
        };
        let page = item_v2::listing_page(Listing::Full, &out, listed.end);
        // What a caller reads is the serialized page, checked.
        items_page_from_value(serde_json::to_value(&page).unwrap()).expect("a valid page")
    }

    /// Follows the listing the way a caller does, with the shared walk guard.
    async fn walk(
        pages: &RecordedPages,
        page_size: Option<usize>,
        limit: Option<u64>,
    ) -> (Vec<ItemsPage>, WalkEnd) {
        let mut guard = Walk::new(50);
        let mut out = Vec::new();
        let mut cursor: Option<String> = None;
        loop {
            let page = one_call(pages, cursor.as_deref(), page_size, limit).await;
            let step = guard.accept(&page);
            out.push(page);
            match step {
                WalkStep::Next(next) => cursor = Some(next),
                WalkStep::Done(end) => return (out, end),
            }
        }
    }

    fn keys(pages: &[ItemsPage]) -> Vec<String> {
        pages
            .iter()
            .flat_map(|page| page.items.iter().map(|item| item.key.clone()))
            .collect()
    }

    fn all_five() -> Vec<String> {
        (1..=5).map(|n| format!("youtube:video:v{n}")).collect()
    }

    // TAC-T-0002 A1.
    #[tokio::test]
    async fn small_pages_reach_natural_exhaustion_without_losing_keys() {
        for page_size in [1usize, 2, 3, 4, 5, 6] {
            let recorded = RecordedPages::five();
            let (pages, end) = walk(&recorded, Some(page_size), None).await;
            assert_eq!(
                keys(&pages),
                all_five(),
                "page_size {page_size}: every key once, in order"
            );
            assert_eq!(
                end,
                WalkEnd {
                    stop_reason: StopReason::Exhausted,
                    complete: true,
                    problem: None
                },
                "page_size {page_size}"
            );
            for page in &pages {
                assert_eq!(page.listing, Listing::Full, "a small page is not a feed");
                assert!(page.items.len() <= page_size);
            }
            let (last, earlier) = pages.split_last().unwrap();
            assert_eq!(last.stop_reason, StopReason::Exhausted);
            assert!(earlier
                .iter()
                .all(|page| page.stop_reason == StopReason::Continue));
            assert_eq!(
                pages.len(),
                5usize.div_ceil(page_size).max(1),
                "page_size {page_size}"
            );
        }

        // One call with no page size is the same walk.
        let recorded = RecordedPages::five();
        let (pages, end) = walk(&recorded, None, None).await;
        assert_eq!((pages.len(), keys(&pages)), (1, all_five()));
        assert!(end.complete);
        assert_eq!(
            *recorded.fetched.borrow(),
            vec!["t2".to_string(), "t3".to_string()]
        );
    }

    // TAC-T-0002 A2.
    #[tokio::test]
    async fn a_total_cap_ends_the_walk_partial_with_limit() {
        for (page_size, limit) in [
            (None, 3u64),
            (Some(2usize), 3),
            (Some(1), 4),
            (Some(2), 2),
            (None, 2),
        ] {
            let recorded = RecordedPages::five();
            let (pages, end) = walk(&recorded, page_size, Some(limit)).await;
            assert_eq!(
                keys(&pages),
                all_five()[..limit as usize],
                "{page_size:?}/{limit}"
            );
            assert_eq!(end.stop_reason, StopReason::Limit, "{page_size:?}/{limit}");
            assert!(!end.complete, "a capped walk is partial");
            let last = pages.last().unwrap();
            assert_eq!((last.listing, &last.next_cursor), (Listing::Full, &None));
        }
        // A cap the listing never reaches does not make it partial.
        for limit in [5u64, 6, 100] {
            let recorded = RecordedPages::five();
            let (pages, end) = walk(&recorded, Some(2), Some(limit)).await;
            assert_eq!(keys(&pages), all_five());
            assert!(
                end.complete && end.stop_reason == StopReason::Exhausted,
                "limit {limit}"
            );
        }
    }

    // TAC-T-0002 A3.
    #[tokio::test]
    async fn a_repeating_token_stops_the_walk_partial() {
        // t2 -> t3 -> t2: a cycle of two, across calls and within one call.
        let cyclic = || {
            RecordedPages::new(
                native_page(&["v1", "v2"], Some("t2")),
                vec![
                    ("t2", Ok(native_page(&["v3", "v4"], Some("t3")))),
                    ("t3", Ok(native_page(&["v5"], Some("t2")))),
                ],
            )
        };
        for page_size in [None, Some(1usize), Some(2), Some(3)] {
            let recorded = cyclic();
            let (pages, end) = walk(&recorded, page_size, None).await;
            assert_eq!(
                keys(&pages),
                all_five(),
                "{page_size:?}: what was read is kept"
            );
            assert_eq!(end.stop_reason, StopReason::Error, "{page_size:?}");
            assert!(
                !end.complete,
                "{page_size:?}: a cycle is never a complete walk"
            );
            let last = pages.last().unwrap();
            let error = last.error.as_ref().expect("a typed error");
            assert_eq!(error.code.as_deref(), Some("cursor_cycle"));
            assert_eq!(error.class, GetErrorClass::Permanent);
            assert!(last.next_cursor.is_none());
            // A small page re-reads its native page; the walk never goes back to t2 after t3.
            let fetched = recorded.fetched.borrow();
            let last_t2 = fetched.iter().rposition(|token| token == "t2");
            let first_t3 = fetched.iter().position(|token| token == "t3");
            assert!(last_t2 < first_t3, "the cycle is not followed: {fetched:?}");
        }

        // A token that names itself.
        let recorded = RecordedPages::new(
            native_page(&["v1"], Some("t2")),
            vec![("t2", Ok(native_page(&["v2"], Some("t2"))))],
        );
        let (pages, end) = walk(&recorded, Some(1), None).await;
        assert_eq!(keys(&pages).len(), 2);
        assert!(!end.complete && end.stop_reason == StopReason::Error);
    }

    #[tokio::test]
    async fn a_failed_page_keeps_what_was_read_and_its_class() {
        let recorded = RecordedPages::new(
            native_page(&["v1", "v2"], Some("t2")),
            vec![("t2", Err(status_error(429, Some("17"))))],
        );
        let (pages, end) = walk(&recorded, None, None).await;
        assert_eq!(keys(&pages).len(), 2);
        assert!(!end.complete && end.stop_reason == StopReason::Error);
        let error = pages[0].error.as_ref().unwrap();
        assert_eq!(
            (error.class, error.retry_after_s),
            (GetErrorClass::RateLimited, Some(17))
        );

        assert_eq!(status_error(503, None).class, GetErrorClass::Transient);
        assert_eq!(
            status_error(503, None).retry_after_s,
            None,
            "none supplied, none invented"
        );
        assert_eq!(status_error(404, None).class, GetErrorClass::Permanent);
        assert_eq!(
            status_error(429, Some("Wed, 21 Oct 2026 07:28:00 GMT")).retry_after_s,
            None,
            "a date is not a number of seconds"
        );
    }

    #[tokio::test]
    async fn a_cursor_stays_with_its_scope_and_holds_no_keys() {
        let recorded = RecordedPages::five();
        let first = one_call(&recorded, None, Some(1), None).await;
        let cursor = first.next_cursor.clone().unwrap();
        let other = ListRequest {
            source: ListSource::Playlist,
            scope: "playlist:PLother",
            cursor: Some(&cursor),
            page_size: Some(1),
            limit: None,
            published_after: None,
        };
        let refused = list_page(&recorded, &other).await.unwrap_err();
        assert!(refused.to_string().contains("playlist:PLrecorded"));
        let garbage = ListRequest {
            cursor: Some("not-a-cursor"),
            scope: SCOPE,
            ..other
        };
        assert!(list_page(&recorded, &garbage).await.is_err());

        let (pages, _) = walk(&RecordedPages::five(), Some(1), None).await;
        for page in &pages {
            if let Some(cursor) = &page.next_cursor {
                let state = ListCursor::decode(cursor, SCOPE).unwrap();
                let text = serde_json::to_string(&state).unwrap();
                assert!(
                    !text.contains("v1") && !text.contains("youtube:video"),
                    "{text}"
                );
                assert!(state.h.len() <= 2);
            }
        }
    }

    #[test]
    fn a_total_cap_does_not_turn_a_playlist_into_a_feed() {
        let mut input = ListVideosInput {
            source: ListSource::Playlist,
            channel: None,
            playlist: Some("PLrecorded".into()),
            limit: Some(3),
            page_size: Some(2),
            cursor: None,
            published_after: None,
            published_within_days: None,
            output_format: OutputFormat::ItemV2,
            max_requests: None,
        };
        assert_eq!(
            item_v2::listing_kind(&input, ListSource::Playlist),
            Listing::Full
        );
        input.published_within_days = Some(7);
        assert_eq!(
            item_v2::listing_kind(&input, ListSource::Playlist),
            Listing::Feed
        );
    }

    #[test]
    fn gone_is_only_what_youtube_says_no_longer_exists() {
        for (status, reason, code) in [
            ("ERROR", "Video unavailable", "video_gone"),
            ("ERROR", "This video is unavailable.", "video_gone"),
            (
                "ERROR",
                "This video has been removed by the uploader",
                "video_gone",
            ),
            (
                "ERROR",
                "This video is no longer available because the account was terminated",
                "video_gone",
            ),
            ("LOGIN_REQUIRED", "This video is private", "video_private"),
            (
                "UNPLAYABLE",
                "The uploader has not made this video available in your country",
                "geo_blocked",
            ),
            (
                "LOGIN_REQUIRED",
                "Sign in to confirm your age",
                "age_restricted",
            ),
            (
                "UNPLAYABLE",
                "This video is unavailable on this device",
                "video_unavailable",
            ),
            (
                "LOGIN_REQUIRED",
                "Sign in to confirm you\u{2019}re not a bot",
                "bot_check",
            ),
            (
                "LOGIN_REQUIRED",
                "Sign in to confirm you're not a bot. This helps protect our community.",
                "bot_check",
            ),
            (
                "LIVE_STREAM_OFFLINE",
                "This live event will begin in 2 hours",
                "video_unplayable",
            ),
        ] {
            let player = json!({"playabilityStatus": {"status": status, "reason": reason}});
            assert_eq!(playability_problem(&player).unwrap().0, code, "{reason}");
        }
        assert!(playability_problem(&json!({"playabilityStatus": {"status": "OK"}})).is_none());
    }

    #[test]
    fn a_bot_check_is_not_an_unreadable_watch_page() {
        let refused = r#"<script>var ytInitialPlayerResponse = {"playabilityStatus":{"status":"LOGIN_REQUIRED","reason":"Sign in to confirm you’re not a bot"}};</script>"#;
        let wall = "<html><h1>Sign in to confirm you&#39;re not a bot</h1></html>";
        for html in [refused, wall] {
            let player = extract_player_response(html);
            let (code, reason) = watch_refusal(html, player.as_ref().ok()).unwrap();
            assert_eq!(code, "bot_check");
            let answer = item_v2::unplayable_answer("vid1", code, &reason);
            assert!(answer.gone.is_empty());
            let failure = &answer.failed["youtube:video:vid1"];
            assert_eq!(failure.class, GetErrorClass::RateLimited);
            assert_eq!(failure.code.as_deref(), Some("bot_check"));
        }
        // The raw answer names it too.
        let raw = extract_player_response(wall).unwrap_err().to_string();
        assert!(raw.contains("bot_check"), "{raw}");
        let player = extract_player_response(refused).unwrap();
        let raw = classify_player_response(&player, "vid1").unwrap_err();
        assert!(raw.to_string().contains("bot_check"), "{raw}");

        // A page that cannot be read and asks for nothing stays unreadable.
        let broken = "<html></html>";
        assert_eq!(watch_refusal(broken, None), None);
        let raw = extract_player_response(broken).unwrap_err().to_string();
        assert!(raw.contains("youtube_data_unparsable"), "{raw}");
    }

    #[test]
    fn captions_refused_by_the_bot_check_say_so() {
        let bot = || (BOT_CHECK, "Sign in to confirm you're not a bot".to_string());
        let failed = ("upstream_request_failed", "empty body".to_string());
        assert_eq!(caption_failure(failed.clone(), bot(), false).0, "bot_check");
        assert_eq!(
            caption_failure(failed.clone(), ("transcripts_disabled", String::new()), false),
            failed
        );
        // A challenge must never become a successful description-only answer.
        let none = ("transcripts_disabled", "no tracks".to_string());
        assert_eq!(caption_failure(none.clone(), bot(), false), none);
        assert_eq!(caption_failure(none, bot(), true), bot());
    }

    /// A YouTube whose visionOS player wants visitor id `visitor==`. `/text` answers captions and
    /// any other caption URL nothing. Counts the player calls.
    async fn serve_youtube(
        vision_captions: &'static str,
    ) -> (String, std::sync::Arc<std::sync::atomic::AtomicUsize>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let (base, count) = (origin.clone(), calls.clone());
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let mut request = String::new();
                let mut buffer = [0u8; 8192];
                // The player call's body is one JSON object, and its last key is videoId.
                while !(request.starts_with("GET") && request.ends_with("\r\n\r\n")
                    || request.contains("\"videoId\"") && request.ends_with('}'))
                {
                    match stream.read(&mut buffer).await {
                        Ok(n) if n > 0 => request.push_str(&String::from_utf8_lossy(&buffer[..n])),
                        _ => break,
                    }
                }
                let body = if request.starts_with("POST /youtubei/v1/player") {
                    count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    if request.contains("x-goog-visitor-id: visitor==\r\n")
                        && request.contains("VISIONOS")
                    {
                        let mut player = player_with_captions(&format!("{base}{vision_captions}"));
                        player.as_object_mut().unwrap().remove("microformat");
                        player.to_string()
                    } else {
                        refused_player().to_string()
                    }
                } else if request.starts_with("GET /challenge") {
                    "Sign in to confirm you're not a bot".to_string()
                } else if request.starts_with("GET /text")
                    || request.starts_with("GET http://video.invalid/text")
                {
                    r#"{"events":[{"tStartMs":0,"dDurationMs":5,"segs":[{"utf8":"hello"}]}]}"#
                        .to_string()
                } else {
                    String::new()
                };
                let answer = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(answer.as_bytes()).await;
            }
        });
        (origin, calls)
    }

    fn player_with_captions(url: &str) -> Value {
        let mut player = player_fixture();
        player["captions"]["playerCaptionsTracklistRenderer"]["captionTracks"] =
            json!([{ "baseUrl": url, "languageCode": "en" }]);
        player
    }

    fn refused_player() -> Value {
        json!({"playabilityStatus": {"status": "LOGIN_REQUIRED",
            "reason": "Sign in to confirm you're not a bot"}})
    }

    const VISITED: &str = r#"<script>ytcfg.set({"VISITOR_DATA":"visitor\u003d\u003d"});</script>"#;

    #[tokio::test]
    async fn only_channel_video_requests_the_brokers_fallback_before_fetching() {
        let direct = Egress::default();
        assert!(channel_proxy_block(&direct, false, "fixture123").is_none());
        let blocked = channel_proxy_block(&direct, true, "fixture123").unwrap();
        let answer = serde_json::to_value(blocked).unwrap();
        assert!(answer["failed"]["youtube:video:fixture123"]["message"]
            .as_str()
            .unwrap()
            .starts_with("blocked:"));

        let (proxy, _) = serve_youtube("/empty").await;
        let mut auth = AuthDetails::new();
        auth.insert("proxy_url".into(), proxy);
        let retry = Egress::from_auth(&auth).unwrap();
        assert!(channel_proxy_block(&retry, true, "fixture123").is_none());
        let client = youtube_http_client(&retry, None, None).unwrap();
        let page = player_with_captions("http://video.invalid/text");
        let captions = fetch_transcript_from_player(&client, &page, true).await.unwrap();
        assert_eq!(captions.text, "hello");
    }

    #[tokio::test]
    async fn only_channel_video_stops_at_a_caption_challenge() {
        let client = youtube_http_client(&Egress::default(), None, None).unwrap();
        let (origin, calls) = serve_youtube("/text").await;
        let page = player_with_captions(&format!("{origin}/challenge"));
        let read = |channel| {
            fetch_player_captions(&client, &origin, &page, "fixture123", Some(VISITED), channel)
        };
        assert_eq!(read(true).await.unwrap_err().0, BOT_CHECK);
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 0);
        assert_eq!(read(false).await.unwrap().text, "hello");
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn a_page_served_with_empty_captions_is_read_through_the_visionos_player() {
        let client = youtube_http_client(&Egress::default(), None, None).unwrap();
        let (origin, _) = serve_youtube("/text").await;
        let page = player_with_captions(&format!("{origin}/empty"));
        let read = |html| fetch_player_captions(&client, &origin, &page, "fixture123", html, false);
        assert_eq!(read(Some(VISITED)).await.unwrap().text, "hello");

        // Without a visitor id there is no second try, and the reason is the empty captions.
        assert_eq!(read(Some("<html>")).await.unwrap_err().0, EMPTY_TRANSCRIPT);
        // A refused second try is the bot check.
        let other = VISITED.replace("visitor", "stale");
        assert_eq!(read(Some(&other)).await.unwrap_err().0, BOT_CHECK);

        // Both empty: owed under a reason of its own, never an item without text.
        let (origin, _) = serve_youtube("/empty").await;
        let empty = fetch_player_captions(&client, &origin, &page, "fixture123", Some(VISITED), false)
            .await
            .unwrap_err();
        assert_eq!(empty.0, EMPTY_TRANSCRIPT);
        let details = parse_video_details(&page, "fixture123").unwrap();
        let answer = item_v2::video_answer("fixture123", &details, Err(empty.0)).unwrap_err();
        let failure = &answer.failed["youtube:video:fixture123"];
        assert_eq!(failure.class, GetErrorClass::Transient);
        assert_eq!(failure.code.as_deref(), Some("empty_transcript"));
    }

    #[tokio::test]
    async fn a_refused_page_with_a_visitor_id_is_tried_once_through_the_visionos_player() {
        let client = youtube_http_client(&Egress::default(), None, None).unwrap();
        let (origin, calls) = serve_youtube("/text").await;
        let mut page = refused_player();
        page["microformat"] = player_fixture()["microformat"].clone();
        let player = player_behind_bot_check(&client, &origin, VISITED, Some(&page), "fixture123")
            .await
            .unwrap();
        let details = parse_video_details(&player, "fixture123").unwrap();
        assert_eq!(details.publish_date.as_deref(), Some("2026-01-02"));
        let captions = fetch_player_captions(&client, &origin, &player, "fixture123", None, false)
            .await
            .unwrap();
        assert_eq!(captions.text, "hello");
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);

        // A refused page without dates: the whole video, with no date and nothing in its place.
        let player = player_behind_bot_check(
            &client,
            &origin,
            VISITED,
            Some(&refused_player()),
            "fixture123",
        )
        .await
        .unwrap();
        let details = parse_video_details(&player, "fixture123").unwrap();
        let read = Ok((
            captions.segments.as_slice(),
            captions.language_code.as_str(),
            captions.is_generated,
        ));
        let item = item_v2::video_answer("fixture123", &details, read).unwrap();
        item.check().expect("an undated video is a full item");
        let undated = serde_json::to_value(&item).unwrap();
        assert_eq!(undated["blocks"][0]["text"], "hello");
        // Only the date tells it from the same video read from a page that gave one.
        let dated = parse_video_details(&player_fixture(), "fixture123").unwrap();
        let dated = item_v2::video_answer("fixture123", &dated, read).unwrap();
        let mut dated = serde_json::to_value(&dated).unwrap();
        let date = dated.as_object_mut().unwrap().remove("published_at");
        assert_eq!(date, Some(json!("2026-01-02T00:00:00+00:00")));
        assert_eq!(undated, dated);

        // Refused by both, it stays the bot check.
        let stale = VISITED.replace("visitor", "stale");
        let error = player_behind_bot_check(&client, &origin, &stale, None, "fixture123")
            .await
            .unwrap_err();
        assert_eq!(error.0, BOT_CHECK);
    }

    #[test]
    fn a_list_page_that_asks_for_a_sign_in_or_a_bot_check_is_a_challenge() {
        let list = Url::parse("https://www.youtube.com/playlist?list=PLx&hl=en").unwrap();
        let sign_in = Url::parse("https://accounts.google.com/v3/signin/identifier").unwrap();
        let consent = Url::parse("https://consent.youtube.com/m?continue=x").unwrap();
        let read = |url: &Url, html: &str| read_list_page(url, html, ListSource::Playlist);
        for (url, html) in [
            (&list, "<p>Sign in to confirm you\u{2019}re not a bot</p>"),
            (
                &list,
                "<script>var ytInitialData = null;</script>Sign in to confirm you&#39;re not a bot",
            ),
            (&list, "<p>Our systems have detected unusual traffic</p>"),
            (&sign_in, "<title>YouTube</title>"),
            (&consent, "<title>Before you continue</title>"),
        ] {
            let end = read(url, html).unwrap_err();
            assert!(matches!(end, ListEnd::Challenge(_)), "{url} {html}");
            let out = serde_json::from_value(json!({"entries": [], "source": "playlist"})).unwrap();
            let page = item_v2::listing_page(crate::item::Listing::Full, &out, end);
            let page = serde_json::to_value(page).unwrap();
            assert_eq!(page["stop_reason"], "challenge");
            assert!(page["error"].is_null());
        }

        // A changed layout is unreadable, even on a page that links to the sign-in.
        let changed = r#"<a href="https://accounts.google.com/ServiceLogin">Sign in</a><script>var ytInitialData = null;</script>"#;
        match read(&list, changed).unwrap_err() {
            ListEnd::Error(error) => {
                assert_eq!(error.code.as_deref(), Some("youtube_data_unparsable"))
            }
            end => panic!("{end:?}"),
        }
        // A listing that can be read is one, whatever its titles say.
        let titled = r#"<script>ytcfg.set({"INNERTUBE_API_KEY":"k","INNERTUBE_CONTEXT":{"client":{"clientName":"WEB","clientVersion":"2"}}});</script><script>var ytInitialData = {"title":"Sign in to confirm you're not a bot, explained"};</script>"#;
        assert!(read(&list, titled).is_ok());
    }

    async fn spawn_counting_server<F>(
        handler: F,
    ) -> (String, std::sync::Arc<std::sync::atomic::AtomicUsize>)
    where
        F: Fn(&str, &str, usize) -> (u16, Vec<(String, String)>, String) + Send + Sync + 'static,
    {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let hits = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let hits_clone = hits.clone();
        let handler = Arc::new(handler);
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let hits = hits_clone.clone();
                let handler = handler.clone();
                tokio::spawn(async move {
                    let mut raw = Vec::new();
                    let mut buf = [0u8; 4096];
                    let header_end = loop {
                        if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                            break pos + 4;
                        }
                        match stream.read(&mut buf).await {
                            Ok(0) | Err(_) => return,
                            Ok(n) => raw.extend_from_slice(&buf[..n]),
                        }
                    };
                    let head = String::from_utf8_lossy(&raw[..header_end]).to_string();
                    let content_len = head
                        .lines()
                        .find_map(|line| {
                            let (k, v) = line.split_once(':')?;
                            k.eq_ignore_ascii_case("content-length")
                                .then(|| v.trim().parse::<usize>().ok())
                                .flatten()
                        })
                        .unwrap_or(0);
                    while raw.len() < header_end + content_len {
                        match stream.read(&mut buf).await {
                            Ok(0) | Err(_) => break,
                            Ok(n) => raw.extend_from_slice(&buf[..n]),
                        }
                    }
                    let req_line = head.lines().next().unwrap_or_default();
                    let body = String::from_utf8_lossy(&raw[header_end..]).to_string();
                    let n = hits.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
                    let (status, headers, resp_body) = handler(req_line, &body, n);
                    let reason = match status {
                        200 => "OK",
                        302 => "Found",
                        500 => "Internal Server Error",
                        _ => "Status",
                    };
                    let mut resp = format!(
                        "HTTP/1.1 {status} {reason}\r\nContent-Length: {}\r\nConnection: close\r\n",
                        resp_body.len()
                    );
                    for (k, v) in headers {
                        resp.push_str(&format!("{k}: {v}\r\n"));
                    }
                    resp.push_str("\r\n");
                    resp.push_str(&resp_body);
                    let _ = stream.write_all(resp.as_bytes()).await;
                });
            }
        });
        (origin, hits)
    }

    fn playlist_html_page(video_id: &str, next_token: Option<&str>) -> String {
        let mut items = vec![json!({
            "playlistVideoRenderer": {
                "videoId": video_id,
                "title": { "runs": [{ "text": format!("Video {video_id}") }] },
                "shortBylineText": { "runs": [{ "text": "Creator" }] }
            }
        })];
        if let Some(token) = next_token {
            items.push(json!({
                "continuationItemRenderer": {
                    "continuationEndpoint": {
                        "continuationCommand": { "token": token }
                    }
                }
            }));
        }
        let data = json!({
            "metadata": { "playlistMetadataRenderer": { "title": "Counting Playlist" } },
            "contents": {
                "twoColumnBrowseResultsRenderer": {
                    "tabs": [{
                        "tabRenderer": {
                            "selected": true,
                            "content": { "playlistVideoListRenderer": { "contents": items } }
                        }
                    }]
                }
            }
        });
        format!(
            r#"<html><script>ytcfg.set({{"INNERTUBE_API_KEY":"k","INNERTUBE_CONTEXT":{{"client":{{"clientName":"WEB","clientVersion":"2"}}}}}});</script><script>var ytInitialData = {data};</script></html>"#
        )
    }

    fn playlist_continuation_json(video_id: &str, next_token: Option<&str>) -> String {
        let mut items = vec![json!({
            "playlistVideoRenderer": {
                "videoId": video_id,
                "title": { "runs": [{ "text": format!("Video {video_id}") }] },
                "shortBylineText": { "runs": [{ "text": "Creator" }] }
            }
        })];
        if let Some(token) = next_token {
            items.push(json!({
                "continuationItemRenderer": {
                    "continuationEndpoint": {
                        "continuationCommand": { "token": token }
                    }
                }
            }));
        }
        json!({
            "onResponseReceivedActions": [{
                "appendContinuationItemsAction": { "continuationItems": items }
            }]
        })
        .to_string()
    }

    fn watch_page_html(player: &Value) -> String {
        format!(
            r#"<html><script>ytcfg.set({{"VISITOR_DATA":"visitor\u003d\u003d"}});</script><script>var ytInitialPlayerResponse = {player};</script></html>"#
        )
    }

    async fn call_youtube_tool(
        connector: &YouTubeConnector,
        tool: &'static str,
        args: Value,
    ) -> CallToolResult {
        connector
            .call_tool(CallToolRequestParam {
                name: Cow::Borrowed(tool),
                arguments: args.as_object().cloned(),
            })
            .await
            .expect("tool call should return Ok")
    }

    #[tokio::test]
    async fn list_max_requests_5_stops_before_6th_request_and_keeps_fetched_items() {
        let (origin, hits) = spawn_counting_server(|req_line, body, _| {
            if req_line.starts_with("GET /playlist") {
                return (
                    200,
                    vec![("Content-Type".into(), "text/html".into())],
                    playlist_html_page("vid00000001", Some("tok2")),
                );
            }
            if req_line.starts_with("POST /youtubei/v1/browse") {
                let parsed: Value = serde_json::from_str(body).unwrap_or_default();
                let tok = parsed["continuation"].as_str().unwrap_or("");
                let idx: usize = tok.strip_prefix("tok").and_then(|s| s.parse().ok()).unwrap_or(2);
                let next = (idx < 8).then(|| format!("tok{}", idx + 1));
                return (
                    200,
                    vec![("Content-Type".into(), "application/json".into())],
                    playlist_continuation_json(&format!("vid0000000{idx}"), next.as_deref()),
                );
            }
            (404, vec![], String::new())
        })
        .await;

        let connector = YouTubeConnector::new(None).await.unwrap().with_origin(origin);

        // item_v2: stops at 5 requests, returns the 5 videos already fetched, never sends a 6th.
        let result = call_youtube_tool(
            &connector,
            "list",
            json!({
                "source": "playlist",
                "playlist": "PLcounting",
                "output_format": "item_v2",
                "max_requests": 5
            }),
        )
        .await;
        assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst), 5);
        let value = result.structured_content.unwrap();
        assert_eq!(value["stop_reason"], "budget");
        assert_eq!(value["request_limit_reached"], true);
        assert_eq!(value["requests_used"], 5);
        assert!(value["next_cursor"].is_null());
        assert_eq!(value["items"].as_array().unwrap().len(), 5);
        let page = crate::item::items_page_from_value(value).unwrap();
        assert_eq!(page.stop_reason, crate::item::StopReason::Budget);
        assert_eq!(page.request_limit_reached, Some(true));
        assert_eq!(page.requests_used, Some(5));

        // raw: same ceiling, returns the 5 already-fetched entries.
        hits.store(0, std::sync::atomic::Ordering::SeqCst);
        let raw_result = call_youtube_tool(
            &connector,
            "list",
            json!({
                "source": "playlist",
                "playlist": "PLcounting",
                "max_requests": 5
            }),
        )
        .await;
        assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst), 5);
        let raw = raw_result.structured_content.unwrap();
        assert_eq!(raw["stop_reason"], "budget");
        assert_eq!(raw["request_limit_reached"], true);
        assert_eq!(raw["requests_used"], 5);
        assert_eq!(raw["entries"].as_array().unwrap().len(), 5);
    }

    #[tokio::test]
    async fn list_max_requests_5_counts_redirects_retries_and_handle_resolution() {
        // 1) Redirect chain: 7 redirects on initial page -> stops after 5 requests, never sends 6th.
        let (origin, hits) = spawn_counting_server(|req_line, _, n| {
            let path = req_line.split_whitespace().nth(1).unwrap_or("/");
            if path.starts_with("/playlist") || path.starts_with("/hop") {
                return (
                    302,
                    vec![("Location".into(), format!("/hop{n}"))],
                    String::new(),
                );
            }
            (200, vec![], String::new())
        })
        .await;
        let connector = YouTubeConnector::new(None).await.unwrap().with_origin(origin);
        let res = call_youtube_tool(
            &connector,
            "list",
            json!({
                "source": "playlist",
                "playlist": "PLredirect",
                "output_format": "item_v2",
                "max_requests": 5
            }),
        )
        .await;
        assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst), 5);
        let val = res.structured_content.unwrap();
        assert_eq!(val["stop_reason"], "budget");
        assert_eq!(val["request_limit_reached"], true);
        assert_eq!(val["requests_used"], 5);
        assert!(val["items"].as_array().unwrap().is_empty());

        // 2) Empty-page retries combined with redirects: each attempt takes 2 requests (redirect + empty),
        //    3rd attempt hits request #5 on the redirect and stops before a 6th request is sent.
        let empty_html = r#"<html><script>ytcfg.set({"INNERTUBE_API_KEY":"k","INNERTUBE_CONTEXT":{"client":{"clientName":"WEB","clientVersion":"2"}}});</script><script>var ytInitialData = {"metadata":{"playlistMetadataRenderer":{"title":"Empty"}}};</script></html>"#;
        let empty_html_owned = empty_html.to_string();
        let (origin2, hits2) = spawn_counting_server(move |req_line, _, _| {
            if req_line.starts_with("GET /playlist") {
                return (
                    302,
                    vec![("Location".into(), "/empty-page".into())],
                    String::new(),
                );
            }
            (
                200,
                vec![("Content-Type".into(), "text/html".into())],
                empty_html_owned.clone(),
            )
        })
        .await;
        let connector2 = YouTubeConnector::new(None).await.unwrap().with_origin(origin2);
        let res2 = call_youtube_tool(
            &connector2,
            "list",
            json!({
                "source": "playlist",
                "playlist": "PLempty",
                "max_requests": 5
            }),
        )
        .await;
        assert_eq!(hits2.load(std::sync::atomic::Ordering::SeqCst), 5);
        let val2 = res2.structured_content.unwrap();
        assert_eq!(val2["stop_reason"], "budget");
        assert_eq!(val2["request_limit_reached"], true);
        assert_eq!(val2["requests_used"], 5);

        // 3) Channel handle resolution (1 req) + initial page (1 req) + 3 continuations = 5 reqs.
        let (origin3, hits3) = spawn_counting_server(|req_line, body, _| {
            if req_line.starts_with("GET /@handle") {
                return (
                    200,
                    vec![("Content-Type".into(), "text/html".into())],
                    r#"<html><link rel="canonical" href="https://www.youtube.com/channel/UCabcdefghij12345"></html>"#.into(),
                );
            }
            if req_line.starts_with("GET /channel/UCabcdefghij12345/videos") {
                return (
                    200,
                    vec![("Content-Type".into(), "text/html".into())],
                    playlist_html_page("vid00000001", Some("tok2")),
                );
            }
            if req_line.starts_with("POST /youtubei/v1/browse") {
                let parsed: Value = serde_json::from_str(body).unwrap_or_default();
                let tok = parsed["continuation"].as_str().unwrap_or("");
                let idx: usize = tok.strip_prefix("tok").and_then(|s| s.parse().ok()).unwrap_or(2);
                let next = format!("tok{}", idx + 1);
                return (
                    200,
                    vec![("Content-Type".into(), "application/json".into())],
                    playlist_continuation_json(&format!("vid0000000{idx}"), Some(&next)),
                );
            }
            (404, vec![], String::new())
        })
        .await;
        let connector3 = YouTubeConnector::new(None).await.unwrap().with_origin(origin3);
        let res3 = call_youtube_tool(
            &connector3,
            "list",
            json!({
                "source": "channel",
                "channel": "@handle",
                "output_format": "item_v2",
                "max_requests": 5
            }),
        )
        .await;
        assert_eq!(hits3.load(std::sync::atomic::Ordering::SeqCst), 5);
        let val3 = res3.structured_content.unwrap();
        assert_eq!(val3["stop_reason"], "budget");
        assert_eq!(val3["request_limit_reached"], true);
        assert_eq!(val3["requests_used"], 5);
    }

    #[tokio::test]
    async fn get_max_requests_5_counts_watch_redirects_player_and_captions_and_never_marks_gone() {
        // Scenario A: /watch redirects 7 times -> stops at 5, never marks gone.
        let (origin, hits) = spawn_counting_server(|_, _, n| {
            (
                302,
                vec![("Location".into(), format!("/watch-hop-{n}"))],
                String::new(),
            )
        })
        .await;
        let connector = YouTubeConnector::new(None).await.unwrap().with_origin(origin);
        let res = call_youtube_tool(
            &connector,
            "get",
            json!({
                "video_id": "fixture1234",
                "output_format": "item_v2",
                "max_requests": 5
            }),
        )
        .await;
        assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst), 5);
        let val = res.structured_content.unwrap();
        assert_eq!(val["request_limit_reached"], true);
        assert_eq!(val["requests_used"], 5);
        assert!(val["gone"].as_array().unwrap().is_empty());
        assert_eq!(
            val["failed"]["youtube:video:fixture1234"]["code"],
            "request_limit"
        );
        let batch = crate::item::get_answer_from_value(val).unwrap();
        assert!(batch.gone.is_empty());
        assert_eq!(batch.request_limit_reached, Some(true));
        assert_eq!(batch.requests_used, Some(5));

        // Scenario B: watch (1) + empty captions (2) + visionOS player (3) + caption redirect hop 1 (4)
        //             + caption redirect hop 2 (5) -> stops before 6th; raw returns title/description
        //             already fetched from watch page; item_v2 never marks gone.
        let origin_holder = Arc::new(std::sync::Mutex::new(String::new()));
        let origin_ref = origin_holder.clone();
        let (origin2, hits2) = spawn_counting_server(move |req_line, _, n| {
            let base = origin_ref.lock().unwrap().clone();
            if req_line.starts_with("GET /watch") {
                let mut player = player_with_captions(&format!("{base}/empty-cap"));
                player["videoDetails"]["videoId"] = json!("fixture1234");
                return (
                    200,
                    vec![("Content-Type".into(), "text/html".into())],
                    watch_page_html(&player),
                );
            }
            if req_line.starts_with("GET /empty-cap") {
                return (200, vec![], String::new());
            }
            if req_line.starts_with("POST /youtubei/v1/player") {
                let mut player = player_with_captions(&format!("{base}/cap-hop-0"));
                player["videoDetails"]["videoId"] = json!("fixture1234");
                return (
                    200,
                    vec![("Content-Type".into(), "application/json".into())],
                    player.to_string(),
                );
            }
            if req_line.starts_with("GET /cap-hop-") {
                return (
                    302,
                    vec![("Location".into(), format!("{base}/cap-hop-{n}"))],
                    String::new(),
                );
            }
            (404, vec![], String::new())
        })
        .await;
        *origin_holder.lock().unwrap() = origin2.clone();
        let connector2 = YouTubeConnector::new(None).await.unwrap().with_origin(origin2);

        let yt_dlp_before = yt_dlp::YT_DLP_INVOCATIONS.load(std::sync::atomic::Ordering::SeqCst);
        let raw_res = call_youtube_tool(
            &connector2,
            "get",
            json!({
                "video_id": "fixture1234",
                "response_format": "detailed",
                "max_requests": 5
            }),
        )
        .await;
        assert_eq!(hits2.load(std::sync::atomic::Ordering::SeqCst), 5);
        assert_eq!(
            yt_dlp::YT_DLP_INVOCATIONS.load(std::sync::atomic::Ordering::SeqCst),
            yt_dlp_before
        );
        let raw_val = raw_res.structured_content.unwrap();
        assert_eq!(raw_val["title"], "Fixture title");
        assert_eq!(raw_val["description"], "Fixture description");
        assert_eq!(raw_val["transcript_unavailable_reason"], "request_limit");
        assert_eq!(raw_val["request_limit_reached"], true);
        assert_eq!(raw_val["requests_used"], 5);
    }

    #[tokio::test]
    async fn get_with_max_requests_never_starts_yt_dlp_fallback_on_failure() {
        let origin_holder = Arc::new(std::sync::Mutex::new(String::new()));
        let origin_ref = origin_holder.clone();
        let (origin, hits) = spawn_counting_server(move |req_line, _, _| {
            let base = origin_ref.lock().unwrap().clone();
            if req_line.starts_with("GET /watch") {
                let mut player = player_with_captions(&format!("{base}/fail-cap"));
                player["videoDetails"]["videoId"] = json!("fixture1234");
                return (
                    200,
                    vec![("Content-Type".into(), "text/html".into())],
                    watch_page_html(&player),
                );
            }
            // Both caption fetch and visionOS player fail with 500, which would normally
            // fall back to yt-dlp when no limit is set.
            (500, vec![], "upstream error".into())
        })
        .await;
        *origin_holder.lock().unwrap() = origin.clone();
        let connector = YouTubeConnector::new(None).await.unwrap().with_origin(origin);

        let yt_dlp_before = yt_dlp::YT_DLP_INVOCATIONS.load(std::sync::atomic::Ordering::SeqCst);
        let res = call_youtube_tool(
            &connector,
            "get",
            json!({
                "video_id": "fixture1234",
                "output_format": "item_v2",
                "max_requests": 5
            }),
        )
        .await;
        let yt_dlp_after = yt_dlp::YT_DLP_INVOCATIONS.load(std::sync::atomic::Ordering::SeqCst);
        assert_eq!(yt_dlp_after, yt_dlp_before, "yt-dlp must not start under max_requests");
        // watch (1) + caption 500 (2) + visionOS 500 (3)
        assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst), 3);
        let val = res.structured_content.unwrap();
        assert_eq!(val["request_limit_reached"], false);
        assert_eq!(val["requests_used"], 3);
        assert!(val["gone"].as_array().unwrap().is_empty());
        assert_eq!(
            val["failed"]["youtube:video:fixture1234"]["code"],
            "upstream_request_failed"
        );
    }

    #[tokio::test]
    async fn default_path_without_max_requests_is_unchanged() {
        // List walks all 7 pages (> 5) and omits request_limit_reached / requests_used.
        let (origin, hits) = spawn_counting_server(|req_line, body, _| {
            if req_line.starts_with("GET /playlist") {
                return (
                    200,
                    vec![("Content-Type".into(), "text/html".into())],
                    playlist_html_page("vid00000001", Some("tok2")),
                );
            }
            if req_line.starts_with("POST /youtubei/v1/browse") {
                let parsed: Value = serde_json::from_str(body).unwrap_or_default();
                let tok = parsed["continuation"].as_str().unwrap_or("");
                let idx: usize = tok.strip_prefix("tok").and_then(|s| s.parse().ok()).unwrap_or(2);
                let next = (idx < 7).then(|| format!("tok{}", idx + 1));
                return (
                    200,
                    vec![("Content-Type".into(), "application/json".into())],
                    playlist_continuation_json(&format!("vid0000000{idx}"), next.as_deref()),
                );
            }
            (404, vec![], String::new())
        })
        .await;
        let connector = YouTubeConnector::new(None).await.unwrap().with_origin(origin);

        let item_list = call_youtube_tool(
            &connector,
            "list",
            json!({
                "source": "playlist",
                "playlist": "PLfull",
                "output_format": "item_v2"
            }),
        )
        .await;
        assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst), 7);
        let list_val = item_list.structured_content.unwrap();
        assert_eq!(list_val["stop_reason"], "exhausted");
        assert_eq!(list_val["items"].as_array().unwrap().len(), 7);
        assert!(list_val.get("request_limit_reached").is_none());
        assert!(list_val.get("requests_used").is_none());

        // Get without max_requests returns bare rzn.item/v2 (no request_limit_reached / requests_used).
        let origin_holder = Arc::new(std::sync::Mutex::new(String::new()));
        let origin_ref = origin_holder.clone();
        let (origin2, hits2) = spawn_counting_server(move |req_line, _, _| {
            let base = origin_ref.lock().unwrap().clone();
            if req_line.starts_with("GET /watch") {
                let mut player = player_with_captions(&format!("{base}/text"));
                player["videoDetails"]["videoId"] = json!("fixture1234");
                return (
                    200,
                    vec![("Content-Type".into(), "text/html".into())],
                    watch_page_html(&player),
                );
            }
            if req_line.starts_with("GET /text") {
                return (
                    200,
                    vec![("Content-Type".into(), "application/json".into())],
                    r#"{"events":[{"tStartMs":0,"dDurationMs":1000,"segs":[{"utf8":"hello world"}]}]}"#.into(),
                );
            }
            (404, vec![], String::new())
        })
        .await;
        *origin_holder.lock().unwrap() = origin2.clone();
        let connector2 = YouTubeConnector::new(None).await.unwrap().with_origin(origin2);

        let item_get = call_youtube_tool(
            &connector2,
            "get",
            json!({
                "video_id": "fixture1234",
                "output_format": "item_v2"
            }),
        )
        .await;
        assert_eq!(hits2.load(std::sync::atomic::Ordering::SeqCst), 2);
        let get_val = item_get.structured_content.unwrap();
        assert_eq!(get_val["type"], "rzn.item/v2");
        assert_eq!(get_val["key"], "youtube:video:fixture1234");
        assert!(get_val.get("request_limit_reached").is_none());
        assert!(get_val.get("requests_used").is_none());

        let raw_get = call_youtube_tool(
            &connector2,
            "get",
            json!({
                "video_id": "fixture1234",
                "response_format": "concise"
            }),
        )
        .await;
        let raw_val = raw_get.structured_content.unwrap();
        assert_eq!(raw_val["chapters"][0]["content"], "hello world");
        assert!(raw_val.get("request_limit_reached").is_none());
        assert!(raw_val.get("requests_used").is_none());

        // With max_requests set and satisfied, item_v2 returns an ItemsBatch with the item and counts.
        let capped_ok = call_youtube_tool(
            &connector2,
            "get",
            json!({
                "video_id": "fixture1234",
                "output_format": "item_v2",
                "max_requests": 5
            }),
        )
        .await;
        let capped_val = capped_ok.structured_content.unwrap();
        assert_eq!(capped_val["request_limit_reached"], false);
        assert_eq!(capped_val["requests_used"], 2);
        let batch = crate::item::get_answer_from_value(capped_val).unwrap();
        assert_eq!(batch.items.len(), 1);
        assert_eq!(batch.items[0].key, "youtube:video:fixture1234");
        assert!(batch.gone.is_empty());
        assert!(batch.failed.is_empty());
        assert_eq!(batch.request_limit_reached, Some(false));
        assert_eq!(batch.requests_used, Some(2));
    }

    #[tokio::test]
    async fn concurrent_calls_on_one_connector_enforce_independent_limits() {
        let alpha_hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let beta_hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let gamma_hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let a_hits = alpha_hits.clone();
        let b_hits = beta_hits.clone();
        let g_hits = gamma_hits.clone();

        let (origin, _) = spawn_counting_server(move |req_line, body, _| {
            if req_line.starts_with("GET /playlist?list=PLalpha") {
                a_hits.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                return (
                    200,
                    vec![("Content-Type".into(), "text/html".into())],
                    playlist_html_page("alp00000001", Some("alpha:2")),
                );
            }
            if req_line.starts_with("GET /playlist?list=PLbeta") {
                b_hits.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                return (
                    200,
                    vec![("Content-Type".into(), "text/html".into())],
                    playlist_html_page("bet00000001", Some("beta:2")),
                );
            }
            if req_line.starts_with("GET /playlist?list=PLgamma") {
                g_hits.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                return (
                    200,
                    vec![("Content-Type".into(), "text/html".into())],
                    playlist_html_page("gam00000001", Some("gamma:2")),
                );
            }
            if req_line.starts_with("POST /youtubei/v1/browse") {
                let parsed: Value = serde_json::from_str(body).unwrap_or_default();
                let tok = parsed["continuation"].as_str().unwrap_or("");
                if let Some((tag, idx_s)) = tok.split_once(':') {
                    let idx: usize = idx_s.parse().unwrap_or(2);
                    let (counter, prefix) = match tag {
                        "alpha" => (&a_hits, "alp"),
                        "beta" => (&b_hits, "bet"),
                        _ => (&g_hits, "gam"),
                    };
                    counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    let next = (idx < 7).then(|| format!("{tag}:{}", idx + 1));
                    return (
                        200,
                        vec![("Content-Type".into(), "application/json".into())],
                        playlist_continuation_json(&format!("{prefix}0000000{idx}"), next.as_deref()),
                    );
                }
            }
            (404, vec![], String::new())
        })
        .await;

        let connector = YouTubeConnector::new(None).await.unwrap().with_origin(origin);

        let (alpha, beta, gamma) = tokio::join!(
            call_youtube_tool(
                &connector,
                "list",
                json!({
                    "source": "playlist",
                    "playlist": "PLalpha",
                    "output_format": "item_v2",
                    "max_requests": 2
                })
            ),
            call_youtube_tool(
                &connector,
                "list",
                json!({
                    "source": "playlist",
                    "playlist": "PLbeta",
                    "output_format": "item_v2",
                    "max_requests": 4
                })
            ),
            call_youtube_tool(
                &connector,
                "list",
                json!({
                    "source": "playlist",
                    "playlist": "PLgamma",
                    "output_format": "item_v2"
                })
            ),
        );

        assert_eq!(alpha_hits.load(std::sync::atomic::Ordering::SeqCst), 2);
        let alpha_val = alpha.structured_content.unwrap();
        assert_eq!(alpha_val["stop_reason"], "budget");
        assert_eq!(alpha_val["request_limit_reached"], true);
        assert_eq!(alpha_val["requests_used"], 2);
        assert_eq!(alpha_val["items"].as_array().unwrap().len(), 2);

        assert_eq!(beta_hits.load(std::sync::atomic::Ordering::SeqCst), 4);
        let beta_val = beta.structured_content.unwrap();
        assert_eq!(beta_val["stop_reason"], "budget");
        assert_eq!(beta_val["request_limit_reached"], true);
        assert_eq!(beta_val["requests_used"], 4);
        assert_eq!(beta_val["items"].as_array().unwrap().len(), 4);

        assert_eq!(gamma_hits.load(std::sync::atomic::Ordering::SeqCst), 7);
        let gamma_val = gamma.structured_content.unwrap();
        assert_eq!(gamma_val["stop_reason"], "exhausted");
        assert_eq!(gamma_val["items"].as_array().unwrap().len(), 7);
        assert!(gamma_val.get("request_limit_reached").is_none());
        assert!(gamma_val.get("requests_used").is_none());
    }

    #[tokio::test]
    async fn default_redirect_path_follows_10_hops_and_rejects_11() {
        let (origin, hits) = spawn_counting_server(|req_line, _, _| {
            let path = req_line.split_whitespace().nth(1).unwrap_or("/");
            if path.starts_with("/playlist?list=PLten") {
                return (302, vec![("Location".into(), "/ten/1".into())], String::new());
            }
            if let Some(step) = path.strip_prefix("/ten/").and_then(|s| s.parse::<usize>().ok()) {
                if step < 10 {
                    return (
                        302,
                        vec![("Location".into(), format!("/ten/{}", step + 1))],
                        String::new(),
                    );
                }
                return (
                    200,
                    vec![("Content-Type".into(), "text/html".into())],
                    playlist_html_page("ten00000001", None),
                );
            }
            if path.starts_with("/playlist?list=PLeleven") {
                return (
                    302,
                    vec![("Location".into(), "/eleven/1".into())],
                    String::new(),
                );
            }
            if let Some(step) = path
                .strip_prefix("/eleven/")
                .and_then(|s| s.parse::<usize>().ok())
            {
                if step < 11 {
                    return (
                        302,
                        vec![("Location".into(), format!("/eleven/{}", step + 1))],
                        String::new(),
                    );
                }
                return (
                    200,
                    vec![("Content-Type".into(), "text/html".into())],
                    playlist_html_page("elv00000001", None),
                );
            }
            (404, vec![], String::new())
        })
        .await;

        let connector = YouTubeConnector::new(None).await.unwrap().with_origin(origin);

        // Without max_requests: 10 redirects succeed (1 initial + 10 hops = 11 requests).
        let ten = call_youtube_tool(
            &connector,
            "list",
            json!({
                "source": "playlist",
                "playlist": "PLten",
                "output_format": "item_v2"
            }),
        )
        .await;
        assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst), 11);
        let ten_val = ten.structured_content.unwrap();
        assert_eq!(ten_val["stop_reason"], "exhausted");
        assert_eq!(ten_val["items"].as_array().unwrap().len(), 1);
        assert!(ten_val.get("request_limit_reached").is_none());
        assert!(ten_val.get("requests_used").is_none());

        // Without max_requests: 11 redirects fail with transport error (not budget).
        hits.store(0, std::sync::atomic::Ordering::SeqCst);
        let eleven = call_youtube_tool(
            &connector,
            "list",
            json!({
                "source": "playlist",
                "playlist": "PLeleven",
                "output_format": "item_v2"
            }),
        )
        .await;
        assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst), 11);
        let eleven_val = eleven.structured_content.unwrap();
        assert_eq!(eleven_val["stop_reason"], "error");
        assert!(eleven_val.get("request_limit_reached").is_none());

        // With max_requests: 15, 11 redirects still fail as transport error (not budget),
        // proving RequestLimitError is matched by error type rather than budget state.
        hits.store(0, std::sync::atomic::Ordering::SeqCst);
        let eleven_capped = call_youtube_tool(
            &connector,
            "list",
            json!({
                "source": "playlist",
                "playlist": "PLeleven",
                "output_format": "item_v2",
                "max_requests": 15
            }),
        )
        .await;
        assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst), 11);
        let eleven_capped_val = eleven_capped.structured_content.unwrap();
        assert_eq!(eleven_capped_val["stop_reason"], "error");
        assert_eq!(eleven_capped_val["request_limit_reached"], false);
        assert_eq!(eleven_capped_val["requests_used"], 11);
    }
}
