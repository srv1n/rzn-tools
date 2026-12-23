//! Slack as a source: the `list`, `get` and `principals` tools over [`SourceHttp`]. Every Slack
//! response is mapped by `item_v2`; this file only pages and calls.
//!
//! Delta: `since` is Unix seconds from the previous listing's `state`. A delta listing reads
//! `conversations.history` from `oldest = since - 7 days`, cut to UTC midnight, so a thread
//! whose root is in that window and got a new reply, and every day in it, is listed again; the
//! walk drops unchanged markers. A reply to an older thread is caught by the next full listing.
//! A `message_deleted` in history is reported in `removed` once its message is seen to be gone: a
//! deleted root that has replies leaves its thread in place.
//!
//! Absence: Slack does not say which channels the app was removed from, so a listing of all its
//! channels is a `feed`. One that names its `channels` is `full`. A channel that could not be read
//! whole (missing, refused, or with messages hidden by the workspace's plan) ends either partial.
//! `gone` needs the same proof: the channel answered and the item is not in it.

use super::item_v2::{self, Channel};
use crate::item::{GetError, GetErrorClass, Item, ItemsBatch, ItemsPage, Listing, PageMode};
use crate::source_http::{
    cut_short, failed_page, failure, is_gone, listed, SourceHttp, Unread, AUTH_FAILED, GONE,
};
use base64::Engine;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet};

pub(crate) const API: &str = "https://slack.com/api";
/// Keys per get call.
pub(super) const GET_BATCH_MAX: u32 = 20;
const PAGE: u32 = 200;
/// The most pages one thread or day reads; past it the item is truncated.
const MAX_PAGES: usize = 50;
/// Clock skew allowed between us and Slack when the next `since` is taken.
const SKEW_S: f64 = 60.0;
const LOOKBACK_S: i64 = 7 * 86_400;
const DAY_S: i64 = 86_400;

pub(super) struct Source<'a> {
    pub http: &'a SourceHttp,
    pub token: Option<&'a str>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct OpenDay {
    day: String,
    count: u64,
    last: String,
}

/// The listing's place: kept in the opaque cursor, so the connector holds no state.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct Cursor {
    /// When the listing began, less the skew: the next delta's `since`.
    started: f64,
    team: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    oldest: Option<String>,
    /// The call named its channels: a key missing from them was deleted.
    #[serde(default)]
    full: bool,
    /// How many channels the listing covers, and those it could not read whole.
    #[serde(default)]
    parts: usize,
    #[serde(default)]
    unread: Unread,
    /// Channels still to read, the current one first.
    queue: Vec<Channel>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    slack: Option<String>,
    /// The current channel's day that the page ended inside.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    open: Option<OpenDay>,
}

fn encode<T: Serialize>(cursor: &T) -> String {
    base64::engine::general_purpose::URL_SAFE_NO_PAD
        .encode(serde_json::to_vec(cursor).unwrap_or_default())
}

fn decode<T: for<'de> Deserialize<'de>>(text: &str) -> Result<T, GetError> {
    base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(text)
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .ok_or_else(|| {
            failure(
                GetErrorClass::Permanent,
                None,
                "cursor is not this connector's".into(),
            )
        })
}

/// Slack's own error codes, typed (https://docs.slack.dev/apis/web-api/#errors).
fn slack_error(method: &str, code: &str) -> GetError {
    let message = format!("{method}: {code}");
    match code {
        "invalid_auth" | "not_authed" | "token_revoked" | "token_expired" | "account_inactive" => {
            failure(GetErrorClass::Permanent, Some(AUTH_FAILED), message)
        }
        // `channel_not_found` is not here: a private channel the app was removed from may answer it.
        "thread_not_found" | "message_not_found" | "user_not_found" => {
            failure(GetErrorClass::Permanent, Some(GONE), message)
        }
        "ratelimited" => GetError {
            class: GetErrorClass::RateLimited,
            retry_after_s: Some(60),
            code: Some("rate_limited".into()),
            message: Some(message),
        },
        "internal_error" | "fatal_error" | "service_unavailable" | "request_timeout" => {
            failure(GetErrorClass::Transient, None, message)
        }
        other => failure(GetErrorClass::Permanent, Some(other), message),
    }
}

/// Slack answered, but the workspace's plan hides older messages, so nothing missing from the
/// answer is known to be deleted.
fn hidden(channel: &str) -> GetError {
    failure(
        GetErrorClass::Permanent,
        Some("history_hidden"),
        format!("{channel}: the workspace's plan hides older messages"),
    )
}

/// How far back a free workspace shows its messages (https://slack.com/help/articles/27204752526611).
const FREE_PLAN_S: i64 = 90 * DAY_S;

/// More messages, but no cursor to read them with.
fn lost_way(value: &Value) -> bool {
    value.get("has_more").and_then(Value::as_bool) == Some(true) && next_cursor(value).is_none()
}

/// `is_limited`: "there are messages before the current result set, but they are beyond the
/// message limit" (https://docs.slack.dev/reference/methods/conversations.history).
fn is_limited(value: &Value) -> bool {
    value.get("is_limited").and_then(Value::as_bool) == Some(true)
}

/// Every page of one read of messages.
struct Messages {
    all: Vec<Value>,
    /// Why the read stopped before the last page, when it did.
    cut: Option<String>,
    /// The plan hides messages older than these.
    limited: bool,
}

fn next_cursor(value: &Value) -> Option<String> {
    value
        .pointer("/response_metadata/next_cursor")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|c| !c.is_empty())
        .map(str::to_string)
}

/// A Unix time as a Slack `ts`.
fn ts_text(seconds: f64) -> String {
    format!("{seconds:.6}")
}

fn day_start(day: &str) -> Option<i64> {
    chrono::NaiveDate::parse_from_str(day, "%Y-%m-%d")
        .ok()?
        .and_hms_opt(0, 0, 0)
        .map(|dt| dt.and_utc().timestamp())
}

fn text_arg(args: &Map<String, Value>, name: &str) -> Option<String> {
    args.get(name)
        .and_then(|v| match v {
            Value::String(s) => Some(s.trim().to_string()),
            Value::Number(n) => Some(n.to_string()),
            _ => None,
        })
        .filter(|s| !s.is_empty())
}

impl Source<'_> {
    pub(super) async fn call(
        &self,
        method: &str,
        query: &[(&str, String)],
    ) -> Result<Value, GetError> {
        let value = self
            .http
            .get_json(&format!("{API}/{method}"), query, self.token)
            .await
            // Slack names a missing thing in a 200 body: a bare 404 says nothing about it.
            .map_err(|error| match is_gone(&error) {
                true => failure(GetErrorClass::Transient, None, error.to_string()),
                false => error,
            })?;
        if value.get("ok").and_then(Value::as_bool) == Some(true) {
            return Ok(value);
        }
        let code = value
            .get("error")
            .and_then(Value::as_str)
            .unwrap_or("unknown_error");
        Err(slack_error(method, code))
    }

    async fn team(&self) -> Result<String, GetError> {
        let value = self.call("auth.test", &[]).await?;
        value
            .get("team_id")
            .and_then(Value::as_str)
            .map(str::to_string)
            .ok_or_else(|| {
                failure(
                    GetErrorClass::Permanent,
                    None,
                    "auth.test names no team".into(),
                )
            })
    }

    /// The channels the app is a member of, by id, and whether Slack's list was read to its end.
    async fn member_channels(
        &self,
        types: &str,
        only: &[String],
        archived: bool,
    ) -> Result<(Vec<Channel>, bool), GetError> {
        let mut channels = Vec::new();
        let mut cursor: Option<String> = None;
        let mut whole = false;
        for _ in 0..MAX_PAGES {
            let mut query = vec![
                ("types", types.to_string()),
                ("exclude_archived", (!archived).to_string()),
                ("limit", PAGE.to_string()),
            ];
            if let Some(c) = &cursor {
                query.push(("cursor", c.clone()));
            }
            let value = self.call("conversations.list", &query).await?;
            channels.extend(
                listed(value.get("channels"), "channels")?
                    .iter()
                    .filter(|c| {
                        c.get("is_member").and_then(Value::as_bool) == Some(true)
                            || c.get("is_im").and_then(Value::as_bool) == Some(true)
                    })
                    .filter_map(Channel::from_slack)
                    .filter(|c| only.is_empty() || only.contains(&c.id)),
            );
            cursor = next_cursor(&value);
            if cursor.is_none() {
                whole = true;
                break;
            }
        }
        channels.sort_by(|a, b| a.id.cmp(&b.id));
        channels.dedup_by(|a, b| a.id == b.id);
        Ok((channels, whole))
    }

    /// Where a listing begins: the channels it covers, archived ones included.
    async fn start(
        &self,
        types: &str,
        only: &[String],
        since: Option<f64>,
    ) -> Result<Cursor, GetError> {
        let started = self.http.now_unix() - SKEW_S;
        let team = self.team().await?;
        let (queue, whole) = self.member_channels(types, only, true).await?;
        let missing: BTreeSet<&String> = only
            .iter()
            .filter(|id| queue.iter().all(|c| c.id != **id))
            .collect();
        let mut parts = queue.len() + missing.len();
        let mut unread = Unread::default();
        for id in missing {
            let message = format!("{id}: the app is not in this channel, or it no longer exists");
            unread.add(
                id,
                failure(
                    GetErrorClass::Permanent,
                    Some("channel_not_listed"),
                    message,
                ),
            );
        }
        if only.is_empty() && !whole {
            let message = format!("more than {MAX_PAGES} pages of channels");
            unread.add(
                "conversations.list",
                failure(GetErrorClass::Permanent, Some("too_many_channels"), message),
            );
            parts += 1;
        }
        Ok(Cursor {
            started,
            team,
            oldest: since.map(|since| {
                let from = since.floor() as i64 - LOOKBACK_S;
                format!("{}.000000", from - from.rem_euclid(DAY_S))
            }),
            full: !only.is_empty(),
            parts,
            unread,
            queue,
            ..Cursor::default()
        })
    }

    /// One page of the listing: one `conversations.history` page of one channel. What Slack
    /// refuses is in the page; an `Err` is the caller's own bad argument.
    pub async fn list(&self, args: &Map<String, Value>) -> Result<ItemsPage, GetError> {
        let since = text_arg(args, "since").map(|s| {
            s.parse::<f64>().map_err(|_| {
                failure(
                    GetErrorClass::Permanent,
                    None,
                    format!("since {s:?} is not Unix seconds"),
                )
            })
        });
        let since = since.transpose()?;
        let mut cursor: Cursor = match text_arg(args, "cursor") {
            Some(text) => decode(&text)?,
            None => {
                let only: Vec<String> = match args.get("channels") {
                    Some(Value::Array(ids)) => ids
                        .iter()
                        .filter_map(Value::as_str)
                        .map(str::to_string)
                        .collect(),
                    Some(Value::String(ids)) => ids
                        .split(',')
                        .map(|s| s.trim().to_string())
                        .filter(|s| !s.is_empty())
                        .collect(),
                    _ => Vec::new(),
                };
                let types = text_arg(args, "types")
                    .unwrap_or_else(|| "public_channel,private_channel".into());
                match self.start(&types, &only, since).await {
                    Ok(cursor) => cursor,
                    Err(error) => return Ok(failed_page(Vec::new(), Listing::Feed, error)),
                }
            }
        };
        let mode = cursor.oldest.as_ref().map(|_| PageMode::Delta);
        // A delta page names only what changed: absence means nothing.
        let listing = if mode.is_none() && cursor.full {
            Listing::Full
        } else {
            Listing::Feed
        };
        let mut items: Vec<Item> = Vec::new();
        let mut removed = Vec::new();
        if let Some(channel) = cursor.queue.first().cloned() {
            let mut query = vec![("channel", channel.id.clone()), ("limit", PAGE.to_string())];
            if let Some(c) = &cursor.slack {
                query.push(("cursor", c.clone()));
            }
            if let Some(oldest) = &cursor.oldest {
                query.push(("oldest", oldest.clone()));
            }
            let value = match self.call("conversations.history", &query).await {
                Ok(value) => value,
                Err(error) if Unread::is_part(&error) => {
                    cursor.unread.add(&channel.id, error);
                    // Nothing more of this channel; its half-read day is not listed.
                    cursor.open = None;
                    json!({"messages": []})
                }
                Err(error) => {
                    let mut page = failed_page(items, listing, error);
                    page.mode = mode;
                    return Ok(page);
                }
            };
            if is_limited(&value) {
                cursor.unread.add(&channel.id, hidden(&channel.id));
            }
            if lost_way(&value) {
                let message = format!("{}: more messages, but no cursor for them", channel.id);
                cursor.unread.add(
                    &channel.id,
                    failure(GetErrorClass::Permanent, Some("no_next_page"), message),
                );
            }
            let messages = match listed(value.get("messages"), "messages") {
                Ok(messages) => messages,
                Err(error) => {
                    let mut page = failed_page(items, listing, error);
                    page.mode = mode;
                    return Ok(page);
                }
            };
            let team = cursor.team.clone();
            for message in messages {
                if let Some(deleted) = item_v2::deleted_ts(message) {
                    // Absence says it in a full listing. In a delta the key needs proof; without
                    // it the next delta, which looks back over this one, asks again.
                    if mode.is_some() {
                        match self.thread_is_deleted(&channel, &deleted).await {
                            Ok(()) => {
                                removed.push(item_v2::thread_key(&team, &channel.id, &deleted))
                            }
                            Err(error) => tracing::info!(%error, "a deletion is not proven"),
                        }
                    }
                } else if item_v2::is_thread_root(message) {
                    items.extend(item_v2::thread_entry(&team, &channel, message));
                } else if item_v2::day_message(message) {
                    let Some(day) = item_v2::ts(message).and_then(|t| item_v2::ts_day(&t)) else {
                        continue;
                    };
                    if cursor.open.as_ref().is_some_and(|open| open.day != day) {
                        if let Some(open) = cursor.open.take() {
                            items.push(item_v2::day_entry(
                                &team, &channel, &open.day, open.count, &open.last,
                            ));
                        }
                    }
                    let open = cursor.open.get_or_insert_with(|| OpenDay {
                        day,
                        ..OpenDay::default()
                    });
                    open.count += 1;
                    let change = item_v2::change_ts(message);
                    if item_v2::ts_order(&change, &open.last).is_gt() {
                        open.last = change;
                    }
                }
            }
            cursor.slack = next_cursor(&value);
            if cursor.slack.is_none() {
                if let Some(open) = cursor.open.take() {
                    items.push(item_v2::day_entry(
                        &team, &channel, &open.day, open.count, &open.last,
                    ));
                }
                cursor.queue.remove(0);
            }
        }
        let mut page = if cursor.queue.is_empty() {
            let started = cursor.started;
            let mut page = cursor.unread.end(items, listing, cursor.parts);
            // Only a listing that read everything moves the delta on.
            page.state = page.proves_end().then(|| ts_text(started));
            page
        } else {
            ItemsPage::new(items, Some(encode(&cursor)), listing)
        };
        page.mode = mode;
        page.removed = removed;
        Ok(page)
    }

    async fn channel(&self, id: &str) -> Result<Channel, GetError> {
        let value = self
            .call("conversations.info", &[("channel", id.to_string())])
            .await?;
        value
            .get("channel")
            .and_then(Channel::from_slack)
            .ok_or_else(|| {
                failure(
                    GetErrorClass::Permanent,
                    None,
                    "conversations.info names no channel".into(),
                )
            })
    }

    /// Every page of a `conversations.history` or `conversations.replies` read.
    async fn messages(
        &self,
        method: &str,
        query: Vec<(&str, String)>,
    ) -> Result<Messages, GetError> {
        let mut read = Messages {
            all: Vec::new(),
            cut: None,
            limited: false,
        };
        let mut cursor: Option<String> = None;
        for _ in 0..MAX_PAGES {
            let mut page_query = query.clone();
            page_query.push(("limit", PAGE.to_string()));
            if let Some(c) = &cursor {
                page_query.push(("cursor", c.clone()));
            }
            let value = self.call(method, &page_query).await?;
            read.all
                .extend_from_slice(listed(value.get("messages"), "messages")?);
            read.limited |= is_limited(&value);
            cursor = next_cursor(&value);
            if cursor.is_none() {
                read.cut = lost_way(&value).then(|| "no cursor for the next page".into());
                return Ok(read);
            }
        }
        read.cut = Some(format!("more than {MAX_PAGES} pages"));
        Ok(read)
    }

    /// Whether a thread Slack did not find, or named as deleted, is gone: `Ok` when the app can
    /// read the channel's history at that place and the root is not there. A deleted root with
    /// replies is still there, as a tombstone.
    async fn thread_is_deleted(&self, channel: &Channel, root_ts: &str) -> Result<(), GetError> {
        let query = [
            ("channel", channel.id.clone()),
            ("latest", root_ts.to_string()),
            ("inclusive", "true".to_string()),
            ("limit", "1".to_string()),
        ];
        let value = self.call("conversations.history", &query).await?;
        if is_limited(&value) {
            return Err(hidden(&channel.id));
        }
        if listed(value.get("messages"), "messages")?
            .iter()
            .any(|m| item_v2::ts(m).as_deref() == Some(root_ts))
        {
            return Err(failure(
                GetErrorClass::Transient,
                None,
                format!(
                    "{}: {root_ts} is in history but not as a thread",
                    channel.id
                ),
            ));
        }
        Ok(())
    }

    async fn get_one(
        &self,
        key: &str,
        channels: &mut BTreeMap<String, Channel>,
    ) -> Result<Option<Item>, GetError> {
        let (_, channel_id, kind, rest) = item_v2::parse_key(key).ok_or_else(|| {
            failure(
                GetErrorClass::Permanent,
                None,
                format!("{key} is not a Slack key"),
            )
        })?;
        let team = item_v2::parse_key(key)
            .map(|(t, ..)| t.to_string())
            .unwrap_or_default();
        if !channels.contains_key(channel_id) {
            let channel = self.channel(channel_id).await?;
            channels.insert(channel_id.to_string(), channel);
        }
        let channel = &channels[channel_id];
        let (item, read) = if kind == "thread" {
            let query = vec![("channel", channel.id.clone()), ("ts", rest.to_string())];
            let read = match self.messages("conversations.replies", query).await {
                Ok(read) if !read.all.is_empty() => read,
                Err(error) if !is_gone(&error) => return Err(error),
                _ => {
                    self.thread_is_deleted(channel, rest).await?;
                    return Ok(None);
                }
            };
            (item_v2::thread_item(&team, channel, &read.all), read)
        } else {
            let start = day_start(rest).ok_or_else(|| {
                failure(GetErrorClass::Permanent, None, format!("{key}: bad day"))
            })?;
            let query = vec![
                ("channel", channel.id.clone()),
                ("oldest", format!("{start}.000000")),
                ("latest", format!("{}.999999", start + DAY_S - 1)),
                ("inclusive", "true".to_string()),
            ];
            let read = self.messages("conversations.history", query).await?;
            // A free workspace hides the day its line passes through message by message. What is
            // left of it would replace the longer day read before.
            if read.limited && (start as f64) < self.http.now_unix() - FREE_PLAN_S as f64 {
                return Err(hidden(&channel.id));
            }
            (item_v2::day_item(&team, channel, rest, &read.all), read)
        };
        if item.is_none() {
            if read.limited {
                return Err(hidden(&channel.id));
            }
            if read.cut.is_some() {
                return Err(cut_short(key));
            }
        }
        Ok(item.map(|mut item| {
            if let Some(reason) = read.cut {
                item.truncated = Some(crate::item::Truncated {
                    reason,
                    returned_blocks: read.all.len() as u64,
                    total_blocks_hint: None,
                });
            }
            item
        }))
    }

    /// Answers per key: an item, `gone` (the channel answered and nothing is left of the item) or
    /// a typed failure. One bad key never fails the others.
    pub async fn get(&self, keys: &[String]) -> ItemsBatch {
        let mut batch = ItemsBatch::default();
        let mut channels = BTreeMap::new();
        for key in keys {
            match self.get_one(key, &mut channels).await {
                Ok(Some(item)) => batch.items.push(item),
                Ok(None) => batch.gone.push(key.clone()),
                Err(error) => {
                    batch.failed.insert(key.clone(), error);
                }
            }
        }
        batch
    }

    /// The source's groups with their members (spec 4.2 item 4): one private channel, DM or
    /// group DM per page, as a `principal` entry whose `fields.members` lists user ids, plus one
    /// `principal` entry per member user with the email `users.info` gives. An email that two
    /// users share is dropped from both: an ambiguous match fails closed. An `Err` is the
    /// caller's own bad argument, as in `list`.
    pub async fn principals(&self, args: &Map<String, Value>) -> Result<ItemsPage, GetError> {
        let cursor = text_arg(args, "cursor")
            .map(|text| decode(&text))
            .transpose()?;
        let types = text_arg(args, "types").unwrap_or_else(|| "private_channel".into());
        Ok(self
            .principals_page(cursor, &types)
            .await
            .unwrap_or_else(|error| failed_page(Vec::new(), Listing::Full, error)))
    }

    async fn principals_page(
        &self,
        cursor: Option<Cursor>,
        types: &str,
    ) -> Result<ItemsPage, GetError> {
        let mut cursor = match cursor {
            Some(cursor) => cursor,
            None => Cursor {
                team: self.team().await?,
                queue: self.member_channels(types, &[], false).await?.0,
                ..Cursor::default()
            },
        };
        let mut items = Vec::new();
        if let Some(channel) = cursor.queue.first().cloned() {
            let team = cursor.team.clone();
            let mut members: Vec<String> = Vec::new();
            let mut page_cursor: Option<String> = None;
            for _ in 0..MAX_PAGES {
                let mut query = vec![("channel", channel.id.clone()), ("limit", PAGE.to_string())];
                if let Some(c) = &page_cursor {
                    query.push(("cursor", c.clone()));
                }
                let value = self.call("conversations.members", &query).await?;
                members.extend(
                    listed(value.get("members"), "members")?
                        .iter()
                        .filter_map(Value::as_str)
                        .map(str::to_string),
                );
                page_cursor = next_cursor(&value);
                if page_cursor.is_none() {
                    break;
                }
            }
            members.sort();
            members.dedup();
            let mut users: Vec<(String, Option<String>, Option<String>)> = Vec::new();
            for id in &members {
                let user = match self.call("users.info", &[("user", id.clone())]).await {
                    Ok(value) => value.get("user").cloned().unwrap_or(Value::Null),
                    Err(error) if is_gone(&error) => continue,
                    Err(error) => return Err(error),
                };
                let flag = |name: &str| user.get(name).and_then(Value::as_bool) == Some(true);
                if flag("deleted") || flag("is_bot") {
                    continue;
                }
                let profile = user.get("profile");
                let email = profile
                    .and_then(|p| p.get("email"))
                    .and_then(Value::as_str)
                    .map(|e| e.trim().to_ascii_lowercase())
                    .filter(|e| e.contains('@'));
                let display = profile
                    .and_then(|p| p.get("real_name").or_else(|| p.get("display_name")))
                    .and_then(Value::as_str)
                    .map(str::to_string);
                users.push((id.clone(), email, display));
            }
            let mut seen: BTreeMap<String, usize> = BTreeMap::new();
            for (_, email, _) in &users {
                if let Some(email) = email {
                    *seen.entry(email.clone()).or_default() += 1;
                }
            }
            let url = format!("https://app.slack.com/client/{team}/{}", channel.id);
            items.push(
                Item::new(
                    format!("slack:{team}:group:{}", channel.id),
                    "principal",
                    url.clone(),
                )
                .with_title(format!("#{}", channel.name))
                .with_fields(json!({
                    "principal_kind": "group",
                    "directory": team,
                    "external_id": channel.id,
                    "members": users.iter().map(|(id, ..)| id.clone()).collect::<Vec<_>>(),
                })),
            );
            for (id, email, display) in users {
                let email = email.filter(|e| seen.get(e) == Some(&1));
                items.push(
                    Item::new(format!("slack:{team}:user:{id}"), "principal", url.clone())
                        .with_title(display.unwrap_or_else(|| id.clone()))
                        .with_fields(json!({
                            "principal_kind": "user",
                            "directory": team,
                            "external_id": id,
                            "email": email,
                        })),
                );
            }
            cursor.queue.remove(0);
        }
        let next = (!cursor.queue.is_empty()).then(|| encode(&cursor));
        Ok(ItemsPage::new(items, next, Listing::Full))
    }
}

/// The keys a get call names: `item_refs` (a batch) or `item_ref`.
pub(super) fn get_keys(args: &Map<String, Value>) -> Vec<String> {
    match (args.get("item_refs"), args.get("item_ref")) {
        (Some(Value::Array(keys)), _) => keys
            .iter()
            .filter_map(Value::as_str)
            .map(str::to_string)
            .collect(),
        (_, Some(Value::String(key))) => vec![key.clone()],
        _ => Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::item::{StopReason, Walk, WalkEnd, WalkStep};
    use crate::source_http::{Exchange, Recording};

    const NOW: f64 = 1_764_700_000.0;

    fn ex(path: &str, query: Value, status: u16, body: Value) -> Exchange {
        Exchange {
            method: "GET".into(),
            url: format!("{API}/{path}"),
            query: serde_json::from_value(query).unwrap(),
            status,
            retry_after: (status == 429).then_some(45),
            body,
        }
    }

    fn http(exchanges: Vec<Exchange>) -> SourceHttp {
        SourceHttp::replay(Recording::new(NOW, exchanges))
    }

    /// Follows a listing the way the platform does: its end, its keys and its delta state.
    async fn walk(http: &SourceHttp, mut args: Value) -> (WalkEnd, Vec<String>, ItemsPage) {
        let source = Source { http, token: None };
        let (mut walk, mut keys) = (Walk::new(100), Vec::new());
        loop {
            let page = source.list(args.as_object().unwrap()).await.unwrap();
            keys.extend(page.items.iter().map(|item| item.key.clone()));
            match walk.accept(&page) {
                WalkStep::Next(cursor) => args["cursor"] = json!(cursor),
                WalkStep::Done(end) => {
                    assert_eq!(end.problem, None);
                    return (end, keys, page);
                }
            }
        }
    }

    async fn get(http: &SourceHttp, keys: &[&str]) -> ItemsBatch {
        let keys: Vec<String> = keys.iter().map(|key| key.to_string()).collect();
        Source { http, token: None }.get(&keys).await
    }

    fn code(error: &GetError) -> Option<&str> {
        error.code.as_deref()
    }

    fn auth() -> Exchange {
        ex(
            "auth.test",
            json!({}),
            200,
            json!({"ok": true, "team_id": "T1"}),
        )
    }

    /// The channel list: `(id, the app is in it, archived)`.
    fn channels(all: &[(&str, bool, bool)]) -> Exchange {
        let all: Vec<Value> = all
            .iter()
            .map(|(id, member, archived)| {
                json!({"id": id, "name": id, "is_private": false, "is_member": member, "is_archived": archived})
            })
            .collect();
        ex(
            "conversations.list",
            json!({"types": "public_channel,private_channel", "exclude_archived": "false", "limit": "200"}),
            200,
            json!({"ok": true, "channels": all}),
        )
    }

    fn history(channel: &str, body: Value) -> Exchange {
        let query = json!({"channel": channel, "limit": "200"});
        ex("conversations.history", query, 200, body)
    }

    fn one_message() -> Value {
        json!({"ok": true, "messages": [
            {"type": "message", "ts": "1764650000.000100", "user": "U1", "text": "hello"}]})
    }

    fn refused(error: &str) -> Value {
        json!({"ok": false, "error": error})
    }

    const C1_DAY: &str = "slack:T1:C1:day:2025-12-02";

    #[tokio::test]
    async fn only_named_channels_read_whole_make_a_complete_listing() {
        // The app was removed from C2: Slack still lists it, but not as a member's channel, and
        // says nothing at all about a private one.
        let list = [("C1", true, false), ("C2", false, false)];
        let http = http(vec![auth(), channels(&list), history("C1", one_message())]);
        let (end, keys, page) = walk(&http, json!({})).await;
        assert_eq!(
            (end.stop_reason, end.complete),
            (StopReason::Exhausted, false)
        );
        assert_eq!(keys, [C1_DAY]);
        assert!(page.state.is_some(), "a feed still moves its delta on");

        let (end, keys, page) = walk(&http, json!({"channels": ["C1"]})).await;
        assert!(end.complete && page.state.is_some());
        assert_eq!(keys, [C1_DAY]);

        let (end, keys, page) = walk(&http, json!({"channels": ["C1", "C2"]})).await;
        assert_eq!((end.stop_reason, end.complete), (StopReason::Limit, false));
        assert_eq!(keys, [C1_DAY], "the lost channel does not cost the other");
        assert_eq!(page.state, None);

        let (end, _, page) = walk(&http, json!({"channels": ["C2"]})).await;
        assert_eq!(end.stop_reason, StopReason::Error);
        assert_eq!(
            code(page.error.as_ref().unwrap()),
            Some("channel_not_listed")
        );
    }

    #[tokio::test]
    async fn an_archived_channel_is_read_and_a_refused_one_costs_only_itself() {
        let list = [("C1", true, false), ("C2", true, true)];
        let both = json!({"channels": ["C1", "C2"]});
        let read = http(vec![
            auth(),
            channels(&list),
            history("C1", one_message()),
            history("C2", one_message()),
        ]);
        let (end, keys, _) = walk(&read, both.clone()).await;
        assert!(end.complete);
        assert_eq!(keys, [C1_DAY, "slack:T1:C2:day:2025-12-02"]);

        for error in ["not_in_channel", "channel_not_found", "missing_scope"] {
            let http = http(vec![
                auth(),
                channels(&list),
                history("C1", refused(error)),
                history("C2", one_message()),
            ]);
            for args in [json!({}), both.clone()] {
                let (end, keys, page) = walk(&http, args).await;
                assert_eq!((end.stop_reason, end.complete), (StopReason::Limit, false));
                assert_eq!(keys, ["slack:T1:C2:day:2025-12-02"], "{error}");
                assert_eq!(page.state, None);
            }
        }
    }

    #[tokio::test]
    async fn hidden_history_and_a_cut_channel_list_end_partial() {
        let mut limited = one_message();
        limited["is_limited"] = json!(true);
        let http_limited = http(vec![
            auth(),
            channels(&[("C1", true, false), ("C2", true, false)]),
            history("C1", limited),
            history("C2", one_message()),
        ]);
        let (end, keys, page) = walk(&http_limited, json!({"channels": ["C1", "C2"]})).await;
        assert_eq!((end.stop_reason, end.complete), (StopReason::Limit, false));
        assert_eq!((keys.len(), page.state), (2, None));

        let mut first = channels(&[("C1", true, false)]);
        first.body["response_metadata"] = json!({"next_cursor": "more"});
        let mut next = first.clone();
        next.query.insert("cursor".into(), "more".into());
        let endless = http(vec![auth(), first, next, history("C1", one_message())]);
        let (end, keys, page) = walk(&endless, json!({})).await;
        assert_eq!(end.stop_reason, StopReason::Limit);
        assert_eq!((keys.len(), page.state), (1, None));
    }

    #[tokio::test]
    async fn a_refused_login_and_a_rate_limit_are_typed_pages() {
        let revoked = || ex("auth.test", json!({}), 200, refused("token_revoked"));
        let (end, _, page) = walk(&http(vec![revoked()]), json!({})).await;
        assert_eq!(end.stop_reason, StopReason::Auth);
        assert_eq!(page.error, None);

        let query = json!({"channel": "C1", "limit": "200"});
        let limited = ex("conversations.history", query, 429, json!({}));
        for args in [json!({}), json!({"since": "1764690000"})] {
            let mut limited = limited.clone();
            if args.get("since").is_some() {
                limited
                    .query
                    .insert("oldest".into(), "1764028800.000000".into());
            }
            let http = http(vec![auth(), channels(&[("C1", true, false)]), limited]);
            let (end, _, page) = walk(&http, args).await;
            assert_eq!(end.stop_reason, StopReason::Error);
            let error = page.error.unwrap();
            assert_eq!(
                (error.class, error.retry_after_s),
                (GetErrorClass::RateLimited, Some(45))
            );
        }

        let http = http(vec![revoked()]);
        let source = Source {
            http: &http,
            token: None,
        };
        let page = source.principals(&Map::new()).await.unwrap();
        assert_eq!(page.stop_reason, StopReason::Auth);
        let args = json!({"cursor": "not-a-cursor"});
        assert!(source.list(args.as_object().unwrap()).await.is_err());
        assert!(source.principals(args.as_object().unwrap()).await.is_err());
    }

    #[tokio::test]
    async fn gone_needs_a_channel_that_answered_without_the_item() {
        const THREAD: &str = "slack:T1:C1:thread:1764650000.000100";
        let info = |body: Value| ex("conversations.info", json!({"channel": "C1"}), 200, body);
        let c1 =
            || info(json!({"ok": true, "channel": {"id": "C1", "name": "c1", "is_private": true}}));
        let no_thread = || {
            let query = json!({"channel": "C1", "ts": "1764650000.000100", "limit": "200"});
            ex(
                "conversations.replies",
                query,
                200,
                refused("thread_not_found"),
            )
        };
        let at_root = |body: Value| {
            let query = json!({"channel": "C1", "latest": "1764650000.000100", "inclusive": "true", "limit": "1"});
            ex("conversations.history", query, 200, body)
        };
        let day = |body: Value| {
            let query = json!({"channel": "C1", "oldest": "1764633600.000000", "latest": "1764719999.999999",
                "inclusive": "true", "limit": "200"});
            ex("conversations.history", query, 200, body)
        };
        let empty = || json!({"ok": true, "messages": []});
        let hidden = || json!({"ok": true, "messages": [], "is_limited": true});
        let no_list = || json!({"ok": true});
        let no_way_on = || json!({"ok": true, "messages": [], "has_more": true});

        // Access lost: the channel itself is not there, or refuses to be read.
        for exchanges in [
            vec![info(refused("channel_not_found"))],
            vec![ex(
                "conversations.info",
                json!({"channel": "C1"}),
                404,
                json!({}),
            )],
            vec![
                c1(),
                no_thread(),
                at_root(refused("not_in_channel")),
                day(refused("not_in_channel")),
            ],
            // The plan hides it.
            vec![c1(), no_thread(), at_root(hidden()), day(hidden())],
            // A success that holds no list is not an empty list.
            vec![c1(), no_thread(), at_root(no_list()), day(no_list())],
            // There is more, and no way to it.
            vec![c1(), no_thread(), at_root(no_list()), day(no_way_on())],
        ] {
            let batch = get(&http(exchanges), &[THREAD, C1_DAY]).await;
            assert_eq!(
                (batch.gone.len(), batch.failed.len()),
                (0, 2),
                "{:?}",
                batch.failed
            );
            assert!(batch.failed.values().all(|e| !is_gone(e)));
        }
        // The channel answered and neither is in it.
        let deleted = http(vec![c1(), no_thread(), at_root(empty()), day(empty())]);
        let batch = get(&deleted, &[THREAD, C1_DAY]).await;
        assert_eq!(batch.gone, [THREAD, C1_DAY]);
    }

    #[tokio::test]
    async fn a_delta_names_only_the_deletions_it_has_seen() {
        const KEPT: &str = "1764650000.000100";
        const GONE_ROOT: &str = "1764650100.000100";
        const HIDDEN: &str = "1764650200.000100";
        let deleted = |ts: &str| json!({"type": "message", "subtype": "message_deleted", "ts": "1764690000.000100", "deleted_ts": ts});
        // A deleted root with replies stays, as a tombstone its replies hang from.
        let tombstone = json!({"type": "message", "subtype": "tombstone", "ts": KEPT, "thread_ts": KEPT,
            "reply_count": 2, "latest_reply": "1764660000.000100", "text": "This message was deleted."});
        let events = json!({"ok": true, "messages": [
            deleted(KEPT), deleted(GONE_ROOT), deleted(HIDDEN), tombstone.clone()]});
        let at = |ts: &str, body: Value| {
            let query = json!({"channel": "C1", "latest": ts, "inclusive": "true", "limit": "1"});
            ex("conversations.history", query, 200, body)
        };
        let mut delta = history("C1", events.clone());
        delta
            .query
            .insert("oldest".into(), "1764028800.000000".into());
        let http = http(vec![
            auth(),
            channels(&[("C1", true, false)]),
            delta,
            history("C1", events),
            at(KEPT, json!({"ok": true, "messages": [tombstone.clone()]})),
            at(GONE_ROOT, json!({"ok": true, "messages": [tombstone]})),
            at(
                HIDDEN,
                json!({"ok": true, "messages": [], "is_limited": true}),
            ),
        ]);
        let (end, keys, page) = walk(&http, json!({"since": "1764690000"})).await;
        assert_eq!(end.stop_reason, StopReason::Exhausted);
        assert_eq!(keys, [format!("slack:T1:C1:thread:{KEPT}")]);
        assert_eq!(page.removed, [format!("slack:T1:C1:thread:{GONE_ROOT}")]);

        // A full walk names no removed key: a page that did would be refused.
        let (end, keys, page) = walk(&http, json!({"channels": ["C1"]})).await;
        assert!(end.complete && page.removed.is_empty());
        assert_eq!(keys.len(), 1);
    }

    #[tokio::test]
    async fn an_answer_without_its_list_never_ends_a_listing_complete() {
        let named = json!({"channels": ["C1"]});
        let one = || channels(&[("C1", true, false)]);
        let mut no_channels = one();
        no_channels.body = json!({"ok": true});
        for exchanges in [
            vec![auth(), no_channels],
            vec![auth(), one(), history("C1", json!({"ok": true}))],
        ] {
            let (end, _, page) = walk(&http(exchanges), named.clone()).await;
            assert_eq!((end.stop_reason, end.complete), (StopReason::Error, false));
            let error = page.error.unwrap();
            assert_eq!(code(&error), Some("malformed_answer"));
            assert_eq!(error.class, GetErrorClass::Transient);
        }

        let mut more = one_message();
        more["has_more"] = json!(true);
        let list = channels(&[("C1", true, false), ("C2", true, false)]);
        let http = http(vec![
            auth(),
            list,
            history("C1", more),
            history("C2", one_message()),
        ]);
        let (end, keys, page) = walk(&http, json!({"channels": ["C1", "C2"]})).await;
        assert_eq!((end.stop_reason, end.complete), (StopReason::Limit, false));
        assert_eq!((keys.len(), page.state), (2, None));
    }

    #[tokio::test]
    async fn a_day_the_free_plan_is_hiding_does_not_replace_the_whole_one() {
        // 90 days before NOW is 2025-09-03T18:26:40Z.
        let read = |start: i64, limited: bool| {
            let query = json!({"channel": "C1", "oldest": format!("{start}.000000"),
                "latest": format!("{}.999999", start + DAY_S - 1), "inclusive": "true", "limit": "200"});
            let ts = format!("{}.000100", start + 80_000);
            let body = json!({"ok": true, "is_limited": limited, "messages": [
                {"type": "message", "ts": ts, "user": "U1", "text": "the last of the day"}]});
            ex("conversations.history", query, 200, body)
        };
        let info = json!({"ok": true, "channel": {"id": "C1", "name": "c1", "is_private": false}});
        let info = ex("conversations.info", json!({"channel": "C1"}), 200, info);
        let (cut, whole) = ("slack:T1:C1:day:2025-09-03", "slack:T1:C1:day:2025-09-04");
        let free = http(vec![
            info.clone(),
            read(1_756_857_600, true),
            read(1_756_944_000, true),
        ]);
        let batch = get(&free, &[cut, whole]).await;
        assert_eq!(code(&batch.failed[cut]), Some("history_hidden"));
        assert_eq!((batch.items.len(), batch.gone.len()), (1, 0));
        assert_eq!(batch.items[0].key, whole);

        let paid = http(vec![info, read(1_756_857_600, false)]);
        assert_eq!(get(&paid, &[cut]).await.items.len(), 1);
    }

    #[test]
    fn errors_are_typed_and_cursors_round_trip() {
        assert_eq!(
            slack_error("m", "token_revoked").code.as_deref(),
            Some(AUTH_FAILED)
        );
        assert!(is_gone(&slack_error("m", "thread_not_found")));
        assert_eq!(
            slack_error("m", "ratelimited").class,
            GetErrorClass::RateLimited
        );
        assert_eq!(
            slack_error("m", "internal_error").class,
            GetErrorClass::Transient
        );
        let cursor = Cursor {
            started: 5.0,
            team: "T1".into(),
            ..Cursor::default()
        };
        let back: Cursor = decode(&encode(&cursor)).unwrap();
        assert_eq!((back.started, back.team.as_str()), (5.0, "T1"));
        assert!(decode::<Cursor>("not-a-cursor").is_err());
        assert_eq!(day_start("2023-11-14"), Some(1_699_920_000));
    }
}
