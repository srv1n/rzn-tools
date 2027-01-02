//! `rzn.item/v2`: the one shape every non-file source delivers to an index.
//!
//! An item is one video, post thread, web page, paper or message thread: who made it, when, where it
//! came out, the facts the source knows about it, the numbers that keep changing, and one flat
//! ordered list of blocks (or, for document-like sources, a pointer to bytes). The design is
//! `docs/plans/any-source/design.md` in the backend repository.
//!
//! MCP carries this as `structuredContent`; called as a library the same structs are handed over.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Number, Value as JsonValue};
use std::collections::{BTreeMap, HashSet};

mod kit;
pub use kit::{
    Acl, AclScope, AuthHint, AuthKind, DeltaHint, PageMode, Principal, PrincipalKind, RateHint,
    Shape, Walk, WalkEnd, WalkStep, LIST_RESET,
};

/// Field names for a publication time the source gave only as a label ("2 weeks ago"). The
/// label and the time it was read are kept; `published_at` stays absent.
pub const PUBLISHED_LABEL_FIELD: &str = "published_label";
pub const PUBLISHED_LABEL_OBSERVED_AT_FIELD: &str = "published_label_observed_at";

pub const ITEM_V2_TYPE: &str = "rzn.item/v2";
pub const ITEMS_V2_TYPE: &str = "rzn.items/v2";
pub const DESCRIBE_V2_TYPE: &str = "rzn.describe/v2";

/// One day, the unit of [`KindDescription::recheck_interval_s`] and
/// [`DeltaHint::full_list_interval_s`].
pub const DAY_S: u64 = 86_400;

/// Facts the source knows about an item or a block. A value is a string, number, boolean, date
/// (an RFC 3339 string) or a list of them.
pub type Fields = BTreeMap<String, JsonValue>;

/// Numbers that keep changing (views, likes, score). Kept outside the content hash.
pub type Counts = BTreeMap<String, Number>;

/// A person, account or place: an author, a channel, a subreddit, a journal, a website.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize, JsonSchema)]
pub struct Party {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
}

impl Party {
    pub fn named(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            id: None,
            url: None,
        }
    }

    pub fn with_id(mut self, id: impl Into<String>) -> Self {
        self.id = Some(id.into());
        self
    }

    pub fn with_url(mut self, url: impl Into<String>) -> Self {
        self.url = Some(url.into());
        self
    }
}

/// Where a block sits inside its item.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum At {
    /// A time range in milliseconds (transcripts, media).
    Time { start_ms: u64, end_ms: u64 },
    /// A character span in the item's text.
    Chars { start: u64, end: u64 },
    /// Position only.
    Order(u64),
}

/// Something a block carries: an image, a video, a link. An image may carry the text read from
/// it: `ocr_text` from an OCR engine (the desktop's macOS Vision at capture), named by
/// `ocr_profile`, and `described_text` from a vision model for an image OCR could not read,
/// named by `described_profile`. The index takes the text only under its own media profile.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize, JsonSchema)]
pub struct Attachment {
    /// image, video, audio, document, link.
    pub kind: String,
    /// Names the attachment inside its item, for text answered later; without one the index
    /// names it `<block id>#<position>`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub alt: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// The text OCR read from the image.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ocr_text: Option<String>,
    /// The OCR engine and mode that read it, e.g. `apple-vision/accurate+language-correction`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ocr_profile: Option<String>,
    /// Characters in `ocr_text`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub characters: Option<u64>,
    /// The OCR engine's mean confidence, 0 to 1.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub confidence: Option<f64>,
    /// A vision model's description of an image OCR could not read.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub described_text: Option<String>,
    /// The vision model profile that described it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub described_profile: Option<String>,
    /// Pixel size of the image (or of the video's frame) as sent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub width: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub height: Option<u32>,
    /// A video's poster image URL.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub poster: Option<String>,
    /// A video's or audio's length.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
    /// A video's caption tracks.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub captions: Vec<Caption>,
    /// Set by the index when it keeps the attachment's bytes: their SHA-256, hex, which names
    /// the row of the source's media table.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content_hash: Option<String>,
    /// Set by the index when it did not keep a video's bytes, e.g. `over_cap`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub video_omitted: Option<String>,
}

/// One caption track of a video.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize, JsonSchema)]
pub struct Caption {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lang: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    pub url: String,
}

/// One unit of an item's text. Items hold a flat, ordered list; a reply names what it answers in
/// `parent`, headings above the block go in `path`.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize, JsonSchema)]
pub struct Block {
    pub id: String,
    /// transcript, paragraph, post, comment, quoted, description, entry, ...
    pub kind: String,
    pub text: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub path: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub at: Option<At>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    /// Set only when it differs from the item's author.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub author: Option<Party>,
    /// Set only when it differs from the item's date.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub published_at: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub fields: Fields,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub counts: Counts,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub attachments: Vec<Attachment>,
}

impl Block {
    pub fn new(id: impl Into<String>, kind: impl Into<String>, text: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            kind: kind.into(),
            text: text.into(),
            ..Self::default()
        }
    }
}

/// Bytes for a document-like source; they go through the file reader for `media_type`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct DocumentRef {
    pub uri: String,
    pub media_type: String,
    /// Hash of what decides a re-read (for a web page, its main text, not the raw HTML).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
    /// The bytes the connector fetched, base64. The index parses these and never fetches the
    /// document a second time.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content_base64: Option<String>,
    /// HTTP validators of this fetch; a caller sends them back on the next get as
    /// `if_none_match` and `if_modified_since`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub etag: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_modified: Option<String>,
    /// The server answered 304 to the validators the get carried: no bytes, nothing changed.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub not_modified: bool,
    /// Set when the fetched bytes are not the page itself (`empty_shell: ...`): a caller with
    /// another route fetches it again through that route.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shell: Option<String>,
}

/// Set when the connector returned fewer blocks than the item has. An index refuses such an item.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct Truncated {
    pub reason: String,
    pub returned_blocks: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub total_blocks_hint: Option<u64>,
}

fn item_type() -> String {
    ITEM_V2_TYPE.to_string()
}

fn items_type() -> String {
    ITEMS_V2_TYPE.to_string()
}

fn one_key() -> u32 {
    1
}

fn describe_type() -> String {
    DESCRIBE_V2_TYPE.to_string()
}

/// Who the author showed an item to (backend design `docs/plans/source-network/design.md` 4.6).
/// `public`: everyone (a public post, video, page). `restricted`: specific people (a direct
/// message, a private group, a connections-only post, a personal calendar). A shared index
/// refuses a restricted item; an item that does not say is restricted.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Audience {
    Public,
    Restricted,
}

/// An item of a private index that is about an item of a shared index (a customer's own note
/// or card on a shared post): the shared index, the shared item's id there, and the one passage
/// or card when the item is about that unit. The shared item's text is never copied.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SharedItem {
    pub index_id: String,
    pub source_item_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unit_id: Option<String>,
}

/// `rzn.item/v2`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct Item {
    #[serde(rename = "type", default = "item_type")]
    #[schemars(extend("const" = "rzn.item/v2"))]
    pub type_field: String,
    /// Identity, one rule per item kind: `youtube:video:<id>`, `x:post:<first post id>`, a URL.
    pub key: String,
    /// video, page, post, thread, paper, entry, ...
    pub kind: String,
    /// Canonical URL; what a citation opens.
    pub url: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// Required on a full item; a listing entry may leave it for `get` to fill.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub author: Option<Party>,
    /// RFC 3339, only when the source gives an exact time. Unknown stays absent; a relative
    /// label goes in `fields.published_label` with `fields.published_label_observed_at`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub published_at: Option<String>,
    /// The place the item came out in: the channel, subreddit, journal or website. Required on a
    /// full item.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub published_in: Option<Party>,
    /// Cheap change signal from the listing (an etag, an edit count, an update time).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub marker: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub fields: Fields,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub counts: Counts,
    /// Empty in a listing entry; `get` fills it. Never set together with `document`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub blocks: Vec<Block>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub document: Option<DocumentRef>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub truncated: Option<Truncated>,
    /// Who the author showed the item to; absent is `restricted`. Every connector sets it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub audience: Option<Audience>,
    /// The shared item this item is about, for an item pushed to a private index.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shared_item: Option<SharedItem>,
    /// Who may read it at the source, for a kind that declares `acl`. Outside the content
    /// hash: the platform maps it to readers, so a permissions change re-parses nothing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub acl: Option<Acl>,
}

impl Item {
    /// A listing entry or the head of a full item. Full items also need an author, a date and a
    /// place of publication.
    pub fn new(key: impl Into<String>, kind: impl Into<String>, url: impl Into<String>) -> Self {
        Self {
            type_field: item_type(),
            key: key.into(),
            kind: kind.into(),
            url: url.into(),
            title: None,
            author: None,
            published_at: None,
            published_in: None,
            marker: None,
            fields: Fields::new(),
            counts: Counts::new(),
            blocks: Vec::new(),
            document: None,
            truncated: None,
            audience: None,
            shared_item: None,
            acl: None,
        }
    }

    /// Who the author showed the item to.
    pub fn with_audience(mut self, audience: Audience) -> Self {
        self.audience = Some(audience);
        self
    }

    /// Everyone sees it: shorthand for [`Audience::Public`].
    pub fn public(self) -> Self {
        self.with_audience(Audience::Public)
    }

    /// Who may read it at the source.
    pub fn with_acl(mut self, acl: Acl) -> Self {
        self.acl = Some(acl);
        self
    }

    /// The item's audience: absent is restricted.
    pub fn audience(&self) -> Audience {
        self.audience.unwrap_or(Audience::Restricted)
    }

    pub fn with_author(mut self, author: Party) -> Self {
        if !author.name.trim().is_empty() {
            self.author = Some(author);
        }
        self
    }

    pub fn with_published_at(mut self, published_at: Option<String>) -> Self {
        self.published_at = published_at.filter(|value| !value.trim().is_empty());
        self
    }

    /// Keeps a relative publication label ("2 weeks ago") and the time it was read, without
    /// inventing `published_at`. An empty label or an `observed_at` that is not a date is dropped.
    pub fn with_published_label(mut self, label: &str, observed_at: &str) -> Self {
        let label = label.trim();
        if label.is_empty() {
            return self;
        }
        self.fields.insert(
            PUBLISHED_LABEL_FIELD.into(),
            JsonValue::String(label.to_string()),
        );
        if let Some(observed) = rfc3339(observed_at) {
            self.fields.insert(
                PUBLISHED_LABEL_OBSERVED_AT_FIELD.into(),
                JsonValue::String(observed),
            );
        }
        self
    }

    pub fn with_published_in(mut self, published_in: Party) -> Self {
        if !published_in.name.trim().is_empty() {
            self.published_in = Some(published_in);
        }
        self
    }

    pub fn with_marker(mut self, marker: Option<String>) -> Self {
        self.marker = marker.filter(|value| !value.trim().is_empty());
        self
    }

    pub fn with_title(mut self, title: impl Into<String>) -> Self {
        let title = title.into();
        if !title.trim().is_empty() {
            self.title = Some(title);
        }
        self
    }

    /// Merge object entries into `fields`, dropping nulls and empty strings.
    pub fn with_fields(mut self, fields: JsonValue) -> Self {
        merge_fields(&mut self.fields, fields);
        self
    }

    /// Merge object entries into `counts`, keeping only numbers.
    pub fn with_counts(mut self, counts: JsonValue) -> Self {
        merge_counts(&mut self.counts, counts);
        self
    }

    /// Checks a full item (from `get` or a push): the listing checks plus a body, unique block ids,
    /// replies that point backwards, and a time range on every transcript block.
    pub fn check(&self) -> Result<(), String> {
        self.check_listed()?;
        match &self.author {
            Some(author) if !author.name.trim().is_empty() => {}
            _ => return Err("author is missing".into()),
        }
        match &self.published_in {
            Some(place) if !place.name.trim().is_empty() => {}
            _ => return Err("published_in is missing".into()),
        }
        match (self.blocks.is_empty(), self.document.is_some()) {
            (false, true) => return Err("an item has blocks or a document, not both".into()),
            (true, false) => return Err("an item needs blocks or a document".into()),
            _ => {}
        }
        if let Some(truncated) = &self.truncated {
            return Err(format!("item is truncated: {}", truncated.reason));
        }
        let mut seen = HashSet::new();
        for block in &self.blocks {
            if block.id.trim().is_empty() {
                return Err("a block has an empty id".into());
            }
            if block.kind.trim().is_empty() {
                return Err(format!("block {} has no kind", block.id));
            }
            if let Some(parent) = &block.parent {
                if !seen.contains(parent.as_str()) {
                    return Err(format!(
                        "block {} names parent {parent}, which is not an earlier block",
                        block.id
                    ));
                }
            }
            if !seen.insert(block.id.as_str()) {
                return Err(format!("block id {} repeats", block.id));
            }
            match block.at {
                Some(At::Time { start_ms, end_ms }) if end_ms < start_ms => {
                    return Err(format!("block {} ends before it starts", block.id));
                }
                Some(At::Chars { start, end }) if end < start => {
                    return Err(format!("block {} ends before it starts", block.id));
                }
                Some(At::Time { .. }) => {}
                _ if block.kind == "transcript" => {
                    return Err(format!("transcript block {} has no time range", block.id));
                }
                _ => {}
            }
            if let Some(date) = &block.published_at {
                check_date(date).map_err(|error| format!("block {}: {error}", block.id))?;
            }
            check_fields(&block.fields).map_err(|error| format!("block {}: {error}", block.id))?;
        }
        Ok(())
    }

    /// Checks what a listing entry must carry: the type and the identity; and any date it gives.
    pub fn check_listed(&self) -> Result<(), String> {
        if self.type_field != ITEM_V2_TYPE {
            return Err(format!(
                "type is {}, expected {ITEM_V2_TYPE}",
                self.type_field
            ));
        }
        for (name, value) in [("key", &self.key), ("kind", &self.kind), ("url", &self.url)] {
            if value.trim().is_empty() {
                return Err(format!("{name} is empty"));
            }
        }
        if let Some(date) = &self.published_at {
            check_date(date)?;
        }
        if let Some(acl) = &self.acl {
            acl.check()?;
            if self.audience() == Audience::Public {
                return Err("an item with an acl is not public".into());
            }
        }
        check_fields(&self.fields)
    }
}

/// A page of items from a list call.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct ItemsPage {
    #[serde(rename = "type", default = "items_type")]
    #[schemars(extend("const" = "rzn.items/v2"))]
    pub type_field: String,
    pub items: Vec<Item>,
    /// Present exactly when `stop_reason` is `continue`.
    #[serde(default)]
    pub next_cursor: Option<String>,
    pub listing: Listing,
    /// Why this page is the last one of the call, or `continue`. Every page says it.
    pub stop_reason: StopReason,
    /// The failure, present exactly when `stop_reason` is `error`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<GetError>,
    /// `delta` when the call took `since`: the items changed since then, nothing more.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<PageMode>,
    /// Keys the source reports deleted since `since` (delta pages only).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub removed: Vec<String>,
    /// On the last page: the `since` of the next delta call.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub state: Option<String>,
    /// True when the caller set a request cap (`max_requests`) and the call stopped at it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_limit_reached: Option<bool>,
    /// Outgoing HTTP requests sent by this call, reported when a request cap was set.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub requests_used: Option<u32>,
}

impl ItemsPage {
    /// A page of a listing that is going well: `continue` with a cursor, `exhausted` without.
    /// A listing that stopped for any other reason uses [`ItemsPage::stopped`] or
    /// [`ItemsPage::failed`].
    pub fn new(items: Vec<Item>, next_cursor: Option<String>, listing: Listing) -> Self {
        let next_cursor = next_cursor.filter(|cursor| !cursor.trim().is_empty());
        let stop_reason = if next_cursor.is_some() {
            StopReason::Continue
        } else {
            StopReason::Exhausted
        };
        Self {
            type_field: items_type(),
            items,
            next_cursor,
            listing,
            stop_reason,
            error: None,
            mode: None,
            removed: Vec::new(),
            state: None,
            request_limit_reached: None,
            requests_used: None,
        }
    }

    /// The last page of a listing that stopped early: `limit`, `budget`, `auth` or `challenge`.
    /// `continue`, `exhausted` and `error` have their own constructors and become `limit` here.
    pub fn stopped(items: Vec<Item>, listing: Listing, reason: StopReason) -> Self {
        let mut page = Self::new(items, None, listing);
        page.stop_reason = match reason {
            StopReason::Continue | StopReason::Exhausted | StopReason::Error => StopReason::Limit,
            partial => partial,
        };
        page
    }

    /// The last page of a listing that failed, with what was read before the failure.
    pub fn failed(items: Vec<Item>, listing: Listing, error: GetError) -> Self {
        let mut page = Self::new(items, None, listing);
        page.stop_reason = StopReason::Error;
        page.error = Some(error);
        page
    }

    /// The page rules: a cursor exactly on `continue`, an error exactly on `error`, a delta
    /// state only at the end, removed keys only in delta mode.
    pub fn check(&self) -> Result<(), String> {
        if self.type_field != ITEMS_V2_TYPE {
            return Err(format!(
                "type is {}, expected {ITEMS_V2_TYPE}",
                self.type_field
            ));
        }
        let cursor = self
            .next_cursor
            .as_deref()
            .is_some_and(|cursor| !cursor.trim().is_empty());
        match (self.stop_reason, cursor, self.next_cursor.is_some()) {
            (StopReason::Continue, false, _) => {
                return Err("stop_reason is continue but next_cursor is missing or empty".into())
            }
            (reason, _, true) if reason != StopReason::Continue => {
                return Err(format!(
                    "stop_reason is {} but the page carries a next_cursor",
                    reason.as_str()
                ))
            }
            _ => {}
        }
        match (self.stop_reason == StopReason::Error, &self.error) {
            (true, None) => return Err("stop_reason is error but the page names no error".into()),
            (false, Some(_)) => {
                return Err(format!(
                    "the page names an error but stop_reason is {}",
                    self.stop_reason.as_str()
                ))
            }
            _ => {}
        }
        if self.state.is_some() && self.stop_reason != StopReason::Exhausted {
            return Err("only an exhausted page carries a delta state".into());
        }
        if !self.removed.is_empty() && self.mode != Some(PageMode::Delta) {
            return Err("removed keys ride a delta page only".into());
        }
        Ok(())
    }

    /// True when this page ends the declared listing. Anything else is partial coverage.
    pub fn proves_end(&self) -> bool {
        self.stop_reason == StopReason::Exhausted
    }
}

/// Why a list call's page is its last, or `continue`. Only `exhausted` says the declared
/// listing ended (and an exhausted `feed` still says nothing about removal). `limit` (a cap
/// on the total, or a local bound), `budget`, `auth`, `challenge` and `error` are partial.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum StopReason {
    Continue,
    Exhausted,
    Limit,
    Budget,
    Auth,
    Challenge,
    Error,
}

impl StopReason {
    pub fn as_str(self) -> &'static str {
        match self {
            StopReason::Continue => "continue",
            StopReason::Exhausted => "exhausted",
            StopReason::Limit => "limit",
            StopReason::Budget => "budget",
            StopReason::Auth => "auth",
            StopReason::Challenge => "challenge",
            StopReason::Error => "error",
        }
    }

    /// The listing stopped before its end.
    pub fn is_partial(self) -> bool {
        !matches!(self, StopReason::Continue | StopReason::Exhausted)
    }
}

/// `full`: the pages name everything in scope, so a key missing from a completed listing was
/// deleted. `feed`: they do not (a search, a front page), so absence means nothing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Listing {
    Full,
    Feed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum FieldOf {
    Item,
    Passage,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum FieldType {
    String,
    Number,
    Date,
    Boolean,
}

/// One field a connector exposes. `of` is a fact about the source; `changes: true` marks a count.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct FieldDescription {
    pub name: String,
    pub of: FieldOf,
    #[serde(rename = "type")]
    pub value_type: FieldType,
    #[serde(default)]
    pub list: bool,
    #[serde(default)]
    pub changes: bool,
}

impl FieldDescription {
    pub fn item(name: &str, value_type: FieldType) -> Self {
        Self {
            name: name.to_string(),
            of: FieldOf::Item,
            value_type,
            list: false,
            changes: false,
        }
    }

    pub fn passage(name: &str, value_type: FieldType) -> Self {
        Self {
            of: FieldOf::Passage,
            ..Self::item(name, value_type)
        }
    }

    pub fn list(mut self) -> Self {
        self.list = true;
        self
    }

    pub fn count(mut self) -> Self {
        self.changes = true;
        self
    }
}

/// A change a listing of a kind can show. A kind that cannot be edited (a YouTube video,
/// whose captions may be regenerated but never mean a new video) declares no `edited`, so a
/// key with a stored version is never fetched again.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ChangeType {
    Created,
    Edited,
    Deleted,
}

impl ChangeType {
    /// Every change: what a kind that declares nothing can produce.
    pub fn all() -> Vec<ChangeType> {
        vec![ChangeType::Created, ChangeType::Edited, ChangeType::Deleted]
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct KindDescription {
    pub kind: String,
    /// The identity rule, for example `youtube:video:<video id>`.
    pub identity: String,
    pub listing: Listing,
    /// The changes a listing of this kind can show; all three when not declared.
    #[serde(default = "ChangeType::all")]
    pub change_types: Vec<ChangeType>,
    /// The most keys one get call takes (`{"item_refs": [...]}`); 1, the default, means one
    /// key per call (`{"item_ref": ...}`).
    #[serde(default = "one_key")]
    pub get_batch_max: u32,
    /// Scope arguments the list tool accepts (channel, playlist, subreddit, ...).
    pub scopes: Vec<String>,
    /// The tool that lists items and the tool that fetches one.
    pub list_tool: String,
    pub get_tool: String,
    pub fields: Vec<FieldDescription>,
    /// The item's structure, which picks the parse step.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shape: Option<Shape>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auth: Option<AuthHint>,
    /// Set when the list tool takes `since` and answers delta pages.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delta: Option<DeltaHint>,
    /// Seconds an item may go without a read while its listing shows no change; then it is due
    /// one, because a listing marker is a hint and misses some changes. Short where the marker
    /// misses edits, long where it shows them. The platform picks each item's moment; absent
    /// means the platform's default. It never makes a kind without `edited` be read again: there
    /// it bounds only the retry of an item still owed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recheck_interval_s: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rate: Option<RateHint>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub acl: Option<AclScope>,
}

/// What a connector exposes, returned once by its `describe` tool.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct Description {
    #[serde(rename = "type", default = "describe_type")]
    #[schemars(extend("const" = "rzn.describe/v2"))]
    pub type_field: String,
    pub connector: String,
    pub kinds: Vec<KindDescription>,
}

impl Description {
    pub fn new(connector: &str, kinds: Vec<KindDescription>) -> Self {
        Self {
            type_field: describe_type(),
            connector: connector.to_string(),
            kinds,
        }
    }
}

/// The fields every item carries, which a description lists first.
pub fn shared_item_fields() -> Vec<FieldDescription> {
    vec![
        FieldDescription::item("title", FieldType::String),
        FieldDescription::item("author", FieldType::String),
        FieldDescription::item("published_at", FieldType::Date),
        FieldDescription::item("published_in", FieldType::String),
        FieldDescription::item("kind", FieldType::String),
    ]
}

/// The schema of a full item: a listing entry's schema with author and place required. The date
/// is optional: unknown stays absent.
pub fn item_schema() -> JsonValue {
    let mut schema = serde_json::to_value(schemars::schema_for!(Item)).unwrap_or(JsonValue::Null);
    if let Some(required) = schema.get_mut("required").and_then(JsonValue::as_array_mut) {
        for name in ["author", "published_in"] {
            if !required.iter().any(|value| value == name) {
                required.push(JsonValue::String(name.to_string()));
            }
        }
    }
    schema
}

pub fn items_page_schema() -> JsonValue {
    serde_json::to_value(schemars::schema_for!(ItemsPage)).unwrap_or(JsonValue::Null)
}

pub fn description_schema() -> JsonValue {
    serde_json::to_value(schemars::schema_for!(Description)).unwrap_or(JsonValue::Null)
}

pub fn merge_fields(fields: &mut Fields, value: JsonValue) {
    let JsonValue::Object(map) = value else {
        return;
    };
    for (key, value) in map {
        match value {
            JsonValue::Null => {}
            JsonValue::String(s) if s.trim().is_empty() => {}
            JsonValue::Array(values) => {
                let values: Vec<JsonValue> = values
                    .into_iter()
                    .filter(|v| {
                        matches!(
                            v,
                            JsonValue::String(_) | JsonValue::Number(_) | JsonValue::Bool(_)
                        )
                    })
                    .collect();
                if !values.is_empty() {
                    fields.insert(key, JsonValue::Array(values));
                }
            }
            JsonValue::Object(_) => {}
            other => {
                fields.insert(key, other);
            }
        }
    }
}

pub fn merge_counts(counts: &mut Counts, value: JsonValue) {
    let JsonValue::Object(map) = value else {
        return;
    };
    for (key, value) in map {
        if let JsonValue::Number(n) = value {
            counts.insert(key, n);
        }
    }
}

/// Fields from a JSON object literal, dropping nulls, empty strings and nested objects.
pub fn fields(value: JsonValue) -> Fields {
    let mut out = Fields::new();
    merge_fields(&mut out, value);
    out
}

/// Counts from a JSON object literal, keeping only numbers.
pub fn counts(value: JsonValue) -> Counts {
    let mut out = Counts::new();
    merge_counts(&mut out, value);
    out
}

/// A source date as RFC 3339: accepts RFC 3339, RFC 2822, `YYYY-MM-DD` and `YYYY-MM-DD HH:MM:SS`
/// (taken as UTC), and Unix seconds.
pub fn rfc3339(value: &str) -> Option<String> {
    use chrono::{DateTime, NaiveDate, NaiveDateTime, TimeZone, Utc};
    let value = value.trim();
    if value.is_empty() {
        return None;
    }
    if let Ok(dt) = DateTime::parse_from_rfc3339(value) {
        return Some(dt.to_rfc3339());
    }
    if let Ok(dt) = DateTime::parse_from_rfc2822(value) {
        return Some(dt.to_rfc3339());
    }
    for format in ["%Y-%m-%d %H:%M:%S", "%Y-%m-%dT%H:%M:%S"] {
        if let Ok(dt) = NaiveDateTime::parse_from_str(value, format) {
            return Some(Utc.from_utc_datetime(&dt).to_rfc3339());
        }
    }
    if let Ok(date) = NaiveDate::parse_from_str(value, "%Y-%m-%d") {
        return date
            .and_hms_opt(0, 0, 0)
            .map(|dt| Utc.from_utc_datetime(&dt).to_rfc3339());
    }
    if let Ok(seconds) = value.parse::<i64>() {
        return Utc
            .timestamp_opt(seconds, 0)
            .single()
            .map(|dt| dt.to_rfc3339());
    }
    None
}

fn check_date(value: &str) -> Result<(), String> {
    chrono::DateTime::parse_from_rfc3339(value)
        .map(|_| ())
        .map_err(|_| format!("published_at {value:?} is not an RFC 3339 date"))
}

fn check_fields(fields: &Fields) -> Result<(), String> {
    for (name, value) in fields {
        let ok = match value {
            JsonValue::String(_) | JsonValue::Number(_) | JsonValue::Bool(_) => true,
            JsonValue::Array(values) => values.iter().all(|v| {
                matches!(
                    v,
                    JsonValue::String(_) | JsonValue::Number(_) | JsonValue::Bool(_)
                )
            }),
            _ => false,
        };
        if !ok {
            return Err(format!(
                "field {name} is not a string, number, boolean or list of them"
            ));
        }
    }
    Ok(())
}

/// Why a get gave no item for a key (connector contract 3.2). `transient`: a timeout, a 5xx or
/// a transport error, retried with backoff. `rate_limited`: a 429 or quota signal; the caller
/// waits `retry_after_s` and the item's attempts are not used up. `permanent`: a retry at the
/// same version cannot help (a contract violation, an unsupported format).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum GetErrorClass {
    Transient,
    RateLimited,
    Permanent,
}

/// A failed get of one key, or a failed list page (`ItemsPage::error`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct GetError {
    pub class: GetErrorClass,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry_after_s: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
}

impl std::fmt::Display for GetError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let class = match self.class {
            GetErrorClass::Transient => "transient",
            GetErrorClass::RateLimited => "rate_limited",
            GetErrorClass::Permanent => "permanent",
        };
        write!(f, "get {class}")?;
        if let Some(code) = &self.code {
            write!(f, " ({code})")?;
        }
        if let Some(after) = self.retry_after_s {
            write!(f, ", retry after {after} s")?;
        }
        if let Some(message) = &self.message {
            write!(f, ": {message}")?;
        }
        Ok(())
    }
}

impl std::error::Error for GetError {}

/// A get's answer, per key (connector contract 2.3): the full items, the keys whose
/// conditional get matched, the keys gone at the source and the keys that failed. One bad key
/// never fails the others. A single-key get may answer a bare `rzn.item/v2` instead.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize, JsonSchema)]
pub struct ItemsBatch {
    #[serde(default)]
    pub items: Vec<Item>,
    #[serde(default)]
    pub not_modified: Vec<String>,
    #[serde(default)]
    pub gone: Vec<String>,
    #[serde(default)]
    pub failed: BTreeMap<String, GetError>,
    /// True when the caller set a request cap (`max_requests`) and the call stopped at it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_limit_reached: Option<bool>,
    /// Outgoing HTTP requests sent by this call, reported when a request cap was set.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub requests_used: Option<u32>,
}

/// Read a get's `structuredContent`: a full `rzn.item/v2`, or a batch answer whose items are
/// each checked. An item that fails its check fails only its own key (`permanent`).
pub fn get_answer_from_value(value: JsonValue) -> Result<ItemsBatch, String> {
    // An item names its key (its `type` may be left out); a batch answer names at least one of
    // its four lists. Anything else is no answer.
    if value.get("key").is_some() || value.get("type").is_some() {
        return item_from_value(value).map(|item| ItemsBatch {
            items: vec![item],
            ..ItemsBatch::default()
        });
    }
    if !["items", "not_modified", "gone", "failed"]
        .iter()
        .any(|field| value.get(*field).is_some())
    {
        return Err("a get answered neither an item nor a result per key".into());
    }
    let raw: ItemsBatch = serde_json::from_value(value).map_err(|e| e.to_string())?;
    let mut batch = ItemsBatch {
        items: Vec::with_capacity(raw.items.len()),
        ..raw
    };
    for item in raw.items {
        match item.check() {
            Ok(()) => batch.items.push(item),
            Err(problem) => {
                batch.failed.insert(
                    item.key.clone(),
                    GetError {
                        class: GetErrorClass::Permanent,
                        retry_after_s: None,
                        code: Some("contract_violation".into()),
                        message: Some(problem),
                    },
                );
            }
        }
    }
    Ok(batch)
}

/// Read `structuredContent` as an item, refusing anything that is not a full `rzn.item/v2`.
pub fn item_from_value(value: JsonValue) -> Result<Item, String> {
    let item: Item = serde_json::from_value(value).map_err(|e| e.to_string())?;
    item.check()?;
    Ok(item)
}

/// Read `structuredContent` as a page, checking each listing entry.
pub fn items_page_from_value(value: JsonValue) -> Result<ItemsPage, String> {
    let page: ItemsPage = serde_json::from_value(value).map_err(|e| e.to_string())?;
    page.check()?;
    for item in &page.items {
        item.check_listed()
            .map_err(|e| format!("{}: {e}", item.key))?;
    }
    Ok(page)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn video() -> Item {
        let mut item = Item::new(
            "youtube:video:abc",
            "video",
            "https://www.youtube.com/watch?v=abc",
        )
        .with_author(Party::named("Channel").with_id("UC1"))
        .with_published_at(Some("2026-03-01T10:00:00Z".into()))
        .with_published_in(Party::named("Channel").with_id("UC1"))
        .with_title("A video")
        .with_fields(json!({"duration_s": 90, "tags": ["sleep"], "empty": "", "none": null}))
        .with_counts(json!({"views": 12, "label": "x"}));
        let mut block = Block::new("t-0", "transcript", "hello");
        block.path = vec!["Intro".into()];
        block.at = Some(At::Time {
            start_ms: 0,
            end_ms: 1000,
        });
        item.blocks.push(block);
        item
    }

    #[test]
    fn an_image_carries_the_text_read_from_it() {
        let value = json!({"kind": "image", "id": "m1", "url": "https://pbs.example/a.jpg",
            "ocr_text": "Q3 revenue 41", "ocr_profile": "apple-vision/accurate+language-correction",
            "characters": 13, "confidence": 0.93});
        let attachment: Attachment = serde_json::from_value(value.clone()).unwrap();
        assert_eq!(attachment.ocr_text.as_deref(), Some("Q3 revenue 41"));
        assert_eq!(serde_json::to_value(&attachment).unwrap(), value);
        let bare = serde_json::to_value(Attachment {
            kind: "image".into(),
            ..Default::default()
        });
        assert_eq!(bare.unwrap(), json!({"kind": "image"}));
    }

    #[test]
    fn a_video_keeps_its_poster_length_captions_and_what_the_index_kept() {
        let value = json!({"kind": "video", "url": "https://video.example/v.mp4",
            "width": 1280, "height": 720, "poster": "https://pbs.example/p.jpg",
            "duration_ms": 31000, "captions": [{"lang": "en", "url": "https://c.example/en.vtt"}],
            "video_omitted": "over_cap"});
        let attachment: Attachment = serde_json::from_value(value.clone()).unwrap();
        assert_eq!(attachment.duration_ms, Some(31_000));
        assert_eq!(attachment.captions[0].lang.as_deref(), Some("en"));
        assert_eq!(serde_json::to_value(&attachment).unwrap(), value);
    }

    #[test]
    fn an_item_that_names_no_audience_is_restricted() {
        let item = video();
        assert_eq!(item.audience(), Audience::Restricted);
        assert!(serde_json::to_value(&item)
            .unwrap()
            .get("audience")
            .is_none());
        let public = video().public();
        assert_eq!(serde_json::to_value(&public).unwrap()["audience"], "public");
        let pushed: Item = serde_json::from_value(json!({
            "key": "note:1", "kind": "note", "url": "https://example.com/n/1",
            "audience": "restricted",
            "shared_item": {"index_id": "ai-compute", "source_item_id": "item-7"}
        }))
        .unwrap();
        assert_eq!(pushed.audience(), Audience::Restricted);
        assert_eq!(pushed.shared_item.unwrap().index_id, "ai-compute");
    }

    #[test]
    fn item_serializes_to_the_documented_shape() {
        let value = serde_json::to_value(video()).unwrap();
        assert_eq!(value["type"], ITEM_V2_TYPE);
        assert_eq!(
            value["blocks"][0]["at"],
            json!({"time": {"start_ms": 0, "end_ms": 1000}})
        );
        assert_eq!(
            value["fields"],
            json!({"duration_s": 90, "tags": ["sleep"]})
        );
        assert_eq!(value["counts"], json!({"views": 12}));
        assert!(item_from_value(value).is_ok());
    }

    #[test]
    fn transcript_block_without_time_is_refused() {
        let mut item = video();
        item.blocks[0].at = Some(At::Order(0));
        assert!(item.check().unwrap_err().contains("no time range"));
    }

    #[test]
    fn blocks_and_document_are_exclusive() {
        let mut item = video();
        item.document = Some(DocumentRef {
            uri: "https://example.com".into(),
            media_type: "text/html".into(),
            ..Default::default()
        });
        assert!(item.check().is_err());
        item.blocks.clear();
        assert!(item.check().is_ok());
        item.document = None;
        assert!(item.check().is_err());
    }

    #[test]
    fn reply_must_point_backwards() {
        let mut item = video();
        let mut reply = Block::new("c-1", "comment", "hi");
        reply.parent = Some("c-9".into());
        item.blocks.push(reply);
        assert!(item.check().unwrap_err().contains("not an earlier block"));
    }

    #[test]
    fn listing_entry_needs_shared_fields() {
        let mut item = video();
        item.blocks.clear();
        item.author = None;
        assert!(item.check_listed().is_ok());
        item.blocks.push(Block::new("p", "paragraph", "x"));
        assert!(item.check().unwrap_err().contains("author"));
        item.published_at = Some("yesterday".into());
        assert!(item.check_listed().is_err());
    }

    #[test]
    fn page_and_description_round_trip() {
        let mut entry = video();
        entry.blocks.clear();
        let page = ItemsPage::new(vec![entry], Some("c2".into()), Listing::Full);
        let value = serde_json::to_value(&page).unwrap();
        assert_eq!(value["listing"], "full");
        assert!(items_page_from_value(value).is_ok());

        let description = Description::new(
            "youtube",
            vec![KindDescription {
                kind: "video".into(),
                identity: "youtube:video:<video id>".into(),
                listing: Listing::Full,
                change_types: vec![ChangeType::Created, ChangeType::Deleted],
                get_batch_max: 1,
                scopes: vec!["playlist".into()],
                list_tool: "list".into(),
                get_tool: "get".into(),
                fields: vec![FieldDescription::item("views", FieldType::Number).count()],
                shape: None,
                auth: None,
                delta: Some(DeltaHint {
                    deletes: false,
                    full_list_interval_s: Some(7 * DAY_S),
                }),
                recheck_interval_s: Some(30 * DAY_S),
                rate: None,
                acl: None,
            }],
        );
        let value = serde_json::to_value(&description).unwrap();
        assert_eq!(value["kinds"][0]["recheck_interval_s"], 2_592_000);
        assert_eq!(
            value["kinds"][0]["delta"],
            json!({"deletes": false, "full_list_interval_s": 604_800})
        );
        assert_eq!(
            value["kinds"][0]["fields"][0],
            json!({"name": "views", "of": "item", "type": "number", "list": false, "changes": true})
        );
        assert_eq!(
            value["kinds"][0]["change_types"],
            json!(["created", "deleted"])
        );
        assert_eq!(
            serde_json::from_value::<Description>(value).unwrap(),
            description
        );
        // A describe written before change types were declared reads as all three, and one
        // without a recheck or full-list interval leaves it to the platform.
        let mut older = serde_json::to_value(&description).unwrap();
        older["kinds"][0]["delta"] = json!({"deletes": true});
        for field in ["change_types", "recheck_interval_s"] {
            older["kinds"][0].as_object_mut().unwrap().remove(field);
        }
        let older: Description = serde_json::from_value(older).unwrap();
        assert_eq!(older.kinds[0].change_types, ChangeType::all());
        assert_eq!(older.kinds[0].recheck_interval_s, None);
        assert_eq!(
            older.kinds[0].delta,
            Some(DeltaHint {
                deletes: true,
                full_list_interval_s: None
            })
        );
        assert_eq!(older.kinds[0].get_batch_max, 1);
    }

    #[test]
    fn a_get_answers_an_item_or_per_key_results() {
        let single = get_answer_from_value(serde_json::to_value(video()).unwrap()).unwrap();
        assert_eq!(single.items.len(), 1);
        assert!(single.gone.is_empty() && single.failed.is_empty());
        let mut untyped = serde_json::to_value(video()).unwrap();
        untyped.as_object_mut().unwrap().remove("type");
        assert_eq!(get_answer_from_value(untyped).unwrap().items.len(), 1);
        assert!(get_answer_from_value(json!({"error": "boom"})).is_err());
        let mut wrong = serde_json::to_value(video()).unwrap();
        wrong["type"] = json!("rzn.items/v2");
        assert!(
            get_answer_from_value(wrong).is_err(),
            "a wrong type is refused"
        );

        let mut broken = video();
        broken.key = "youtube:video:bad".into();
        broken.blocks.clear();
        let batch = get_answer_from_value(json!({
            "items": [serde_json::to_value(video()).unwrap(), serde_json::to_value(broken).unwrap()],
            "gone": ["youtube:video:gone"],
            "failed": {"youtube:video:slow": {"class": "rate_limited", "retry_after_s": 30}},
        }))
        .unwrap();
        assert_eq!(batch.items.len(), 1, "a broken item fails only its own key");
        assert_eq!(batch.gone, vec!["youtube:video:gone".to_string()]);
        assert_eq!(
            batch.failed["youtube:video:slow"].class,
            GetErrorClass::RateLimited
        );
        assert_eq!(batch.failed["youtube:video:slow"].retry_after_s, Some(30));
        assert_eq!(
            batch.failed["youtube:video:bad"].class,
            GetErrorClass::Permanent
        );
    }

    #[test]
    fn kit_fields_are_optional_and_an_acl_never_rides_a_public_item() {
        let page: ItemsPage = serde_json::from_value(json!({
            "items": [], "next_cursor": null, "listing": "feed", "stop_reason": "exhausted",
            "mode": "delta", "removed": ["k:1"], "state": "1700000000.000000"
        }))
        .unwrap();
        assert_eq!((page.mode, page.removed.len()), (Some(PageMode::Delta), 1));
        let plain = serde_json::to_value(ItemsPage::new(vec![], None, Listing::Full)).unwrap();
        assert!(plain.get("mode").is_none() && plain.get("removed").is_none());

        let group = Principal {
            kind: PrincipalKind::Group,
            id: "C1".into(),
            directory: "T1".into(),
            email: None,
            display: None,
        };
        let mut item = video().with_acl(Acl::of(vec![group]));
        item.check().unwrap();
        let value = serde_json::to_value(&item).unwrap();
        assert_eq!(value["acl"]["principals"][0]["kind"], "group");
        assert!(item
            .clone()
            .public()
            .check()
            .unwrap_err()
            .contains("not public"));
        item.acl = Some(Acl::default());
        assert!(
            item.check().is_err(),
            "an acl must name principals or why it is unreadable"
        );
        item.acl = Some(Acl::unreadable("refused"));
        item.check().unwrap();
    }

    fn entry(key: &str) -> Item {
        Item::new(key, "video", format!("https://example.test/{key}"))
    }

    // TAC-T-0001 A1.
    #[test]
    fn only_continue_carries_a_nonempty_next_cursor() {
        let more = ItemsPage::new(vec![entry("a")], Some("c2".into()), Listing::Full);
        assert_eq!(more.stop_reason, StopReason::Continue);
        let value = serde_json::to_value(&more).unwrap();
        assert_eq!(
            (&value["stop_reason"], &value["next_cursor"]),
            (&json!("continue"), &json!("c2"))
        );
        items_page_from_value(value).unwrap();

        // An empty cursor is no cursor: the page ends the listing instead of looping on "".
        let last = ItemsPage::new(vec![entry("b")], Some("  ".into()), Listing::Full);
        assert_eq!(
            (last.stop_reason, &last.next_cursor),
            (StopReason::Exhausted, &None)
        );

        for reason in ["exhausted", "limit", "budget", "auth", "challenge"] {
            let ok = json!({"type": ITEMS_V2_TYPE, "items": [], "listing": "full", "stop_reason": reason});
            let page = items_page_from_value(ok).unwrap_or_else(|e| panic!("{reason}: {e}"));
            assert!(page.next_cursor.is_none());
            let bad = json!({"type": ITEMS_V2_TYPE, "items": [], "listing": "full",
                "stop_reason": reason, "next_cursor": "c2"});
            assert!(
                items_page_from_value(bad)
                    .unwrap_err()
                    .contains("next_cursor"),
                "{reason}"
            );
        }
        for cursor in [json!(null), json!(""), json!("  ")] {
            let bad = json!({"type": ITEMS_V2_TYPE, "items": [], "listing": "full",
                "stop_reason": "continue", "next_cursor": cursor});
            assert!(items_page_from_value(bad).unwrap_err().contains("continue"));
        }
    }

    // TAC-T-0001 A2.
    #[test]
    fn missing_or_contradictory_termination_never_reads_as_a_full_walk() {
        // No stop_reason: not a page at all.
        let missing =
            json!({"type": ITEMS_V2_TYPE, "items": [], "listing": "full", "next_cursor": null});
        assert!(items_page_from_value(missing)
            .unwrap_err()
            .contains("stop_reason"));
        let unknown =
            json!({"type": ITEMS_V2_TYPE, "items": [], "listing": "full", "stop_reason": "done"});
        assert!(items_page_from_value(unknown).is_err());

        // Contradictions the type can hold are refused by the walk.
        let mut contradictory = ItemsPage::new(vec![entry("a")], Some("c2".into()), Listing::Full);
        contradictory.stop_reason = StopReason::Exhausted;
        let end = match Walk::new(10).accept(&contradictory) {
            WalkStep::Done(end) => end,
            step => panic!("{step:?}"),
        };
        assert!(!end.complete && end.stop_reason == StopReason::Error);

        // A clean full walk is complete; the same walk as a feed is not.
        let mut walk = Walk::new(10);
        let first = ItemsPage::new(vec![entry("a")], Some("c2".into()), Listing::Full);
        assert_eq!(walk.accept(&first), WalkStep::Next("c2".into()));
        let last = ItemsPage::new(vec![entry("b")], None, Listing::Full);
        assert_eq!(
            walk.accept(&last),
            WalkStep::Done(WalkEnd {
                stop_reason: StopReason::Exhausted,
                complete: true,
                problem: None
            })
        );
        let feed = ItemsPage::new(vec![entry("b")], None, Listing::Feed);
        assert!(matches!(Walk::new(10).accept(&feed), WalkStep::Done(end) if !end.complete));

        // Capped: partial, whatever the listing.
        let capped = ItemsPage::stopped(vec![entry("a")], Listing::Full, StopReason::Limit);
        assert!(!capped.proves_end());
        assert!(matches!(Walk::new(10).accept(&capped),
            WalkStep::Done(end) if !end.complete && end.stop_reason == StopReason::Limit));

        // A cycle of any length (c2 -> c3 -> c2) stops partial.
        let mut walk = Walk::new(10);
        let page = |cursor: &str| ItemsPage::new(vec![], Some(cursor.into()), Listing::Full);
        assert_eq!(walk.accept(&page("c2")), WalkStep::Next("c2".into()));
        assert_eq!(walk.accept(&page("c3")), WalkStep::Next("c3".into()));
        assert!(matches!(walk.accept(&page("c2")),
            WalkStep::Done(end) if !end.complete && end.stop_reason == StopReason::Error));

        // The local bound stops partial with limit.
        let mut walk = Walk::new(2);
        assert_eq!(walk.accept(&page("c2")), WalkStep::Next("c2".into()));
        assert!(matches!(walk.accept(&page("c3")),
            WalkStep::Done(end) if !end.complete && end.stop_reason == StopReason::Limit));

        // A listing that turns from full to feed mid-walk is refused.
        let mut walk = Walk::new(10);
        assert_eq!(walk.accept(&page("c2")), WalkStep::Next("c2".into()));
        assert!(matches!(walk.accept(&feed), WalkStep::Done(end) if !end.complete));

        // A delta state on a page that did not reach the end is refused.
        let mut early = ItemsPage::stopped(vec![], Listing::Full, StopReason::Budget);
        early.state = Some("s1".into());
        assert!(early.check().is_err());
    }

    // TAC-T-0001 A3.
    #[test]
    fn a_failed_page_keeps_its_class_and_retry_after() {
        let error = GetError {
            class: GetErrorClass::RateLimited,
            retry_after_s: Some(30),
            code: Some("http_429".into()),
            message: None,
        };
        let page = ItemsPage::failed(vec![entry("a")], Listing::Full, error.clone());
        let value = serde_json::to_value(&page).unwrap();
        assert_eq!(value["stop_reason"], "error");
        assert_eq!(
            value["error"],
            json!({"class": "rate_limited", "retry_after_s": 30, "code": "http_429"})
        );
        let back = items_page_from_value(value).unwrap();
        assert_eq!(
            (back.error, back.items.len(), back.next_cursor),
            (Some(error), 1, None)
        );

        for class in ["transient", "permanent"] {
            let value = json!({"type": ITEMS_V2_TYPE, "items": [], "listing": "feed",
                "stop_reason": "error", "error": {"class": class}});
            let page = items_page_from_value(value).unwrap();
            assert_eq!(
                page.error.unwrap().retry_after_s,
                None,
                "none supplied, none invented"
            );
        }
        let nameless =
            json!({"type": ITEMS_V2_TYPE, "items": [], "listing": "feed", "stop_reason": "error"});
        assert!(items_page_from_value(nameless).is_err());
        let stray = json!({"type": ITEMS_V2_TYPE, "items": [], "listing": "feed",
            "stop_reason": "exhausted", "error": {"class": "transient"}});
        assert!(items_page_from_value(stray).is_err());
    }

    // TAC-T-0001 A4.
    #[test]
    fn a_relative_date_keeps_its_label_and_invents_no_published_at() {
        let mut item = video();
        item.published_at = None;
        let item = item.with_published_label("2 weeks ago", "2026-12-20T09:00:00Z");
        item.check().expect("a full item needs no date");
        let value = serde_json::to_value(&item).unwrap();
        assert!(value.get("published_at").is_none());
        assert_eq!(value["fields"]["published_label"], "2 weeks ago");
        assert_eq!(
            value["fields"]["published_label_observed_at"],
            "2026-12-20T09:00:00+00:00"
        );
        let back = item_from_value(value).unwrap();
        assert_eq!(back.published_at, None);

        // Unknown stays absent: no label, no fields, no date.
        let mut unknown = video();
        unknown.published_at = None;
        let unknown = unknown.with_published_label("  ", "2026-12-20T09:00:00Z");
        assert!(!unknown.fields.contains_key(PUBLISHED_LABEL_FIELD));
        assert!(serde_json::to_value(&unknown)
            .unwrap()
            .get("published_at")
            .is_none());
        // A label is never accepted as the date itself.
        assert!(unknown
            .with_published_at(Some("2 weeks ago".into()))
            .check()
            .is_err());
    }

    // TAC-T-0001 A5 (native and MCP; the CLI side is in rzn_tools_cli).
    #[test]
    fn native_and_mcp_carry_the_same_page() {
        let error = GetError {
            class: GetErrorClass::Transient,
            retry_after_s: Some(5),
            code: None,
            message: Some("timeout".into()),
        };
        for page in [
            ItemsPage::new(vec![entry("a")], Some("c2".into()), Listing::Full),
            ItemsPage::new(vec![entry("a")], None, Listing::Feed),
            ItemsPage::stopped(vec![entry("a")], Listing::Full, StopReason::Limit),
            ItemsPage::failed(vec![], Listing::Feed, error),
        ] {
            let native = serde_json::to_value(&page).unwrap();
            let mcp = crate::utils::structured_result(&page)
                .unwrap()
                .structured_content
                .unwrap();
            assert_eq!(mcp, native);
            assert_eq!(items_page_from_value(mcp).unwrap(), page);
        }
    }

    #[test]
    fn dates_normalize_to_rfc3339() {
        assert_eq!(
            rfc3339("2026-01-02").as_deref(),
            Some("2026-01-02T00:00:00+00:00")
        );
        assert_eq!(
            rfc3339("Tue, 1 Jul 2003 10:52:37 +0200").as_deref(),
            Some("2003-07-01T10:52:37+02:00")
        );
        assert_eq!(
            rfc3339("1700000000").as_deref(),
            Some("2023-11-14T22:13:20+00:00")
        );
        assert!(rfc3339("yesterday").is_none());
    }

    #[test]
    fn schemas_name_the_required_fields() {
        let schema = item_schema();
        let required: Vec<&str> = schema["required"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|v| v.as_str())
            .collect();
        for name in ["key", "kind", "url", "author", "published_in"] {
            assert!(required.contains(&name), "{name} not required");
        }
        assert!(
            !required.contains(&"published_at"),
            "an unknown date stays absent"
        );
        let page_required = items_page_schema()["required"].clone();
        assert!(page_required
            .as_array()
            .unwrap()
            .contains(&json!("stop_reason")));
        assert!(items_page_schema()["required"].as_array().is_some());
        assert!(description_schema()["required"].as_array().is_some());
    }
}
