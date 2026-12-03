//! Slack as a source: the `list`, `get` and `principals` tools over [`SourceHttp`]. Every Slack
//! response is mapped by `item_v2`; this file only pages and calls.
//!
//! Delta: `since` is Unix seconds from the previous listing's `state`. A delta listing reads
//! `conversations.history` from `oldest = since - 7 days`, cut to UTC midnight, so a thread
//! whose root is in that window and got a new reply, and every day in it, is listed again; the
//! walk drops unchanged markers. A reply to an older thread is caught by the weekly full
//! listing, whose absent keys are deletes. A `message_deleted` in history is reported in
//! `removed`.

use super::item_v2::{self, Channel};
use crate::item::{GetError, GetErrorClass, Item, ItemsBatch, ItemsPage, Listing, PageMode};
use crate::source_http::{failure, is_gone, SourceHttp, AUTH_FAILED, GONE};
use base64::Engine;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;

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
        "channel_not_found" | "thread_not_found" | "message_not_found" | "user_not_found" => {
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

fn next_cursor(value: &Value) -> Option<String> {
    value
        .pointer("/response_metadata/next_cursor")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|c| !c.is_empty())
        .map(str::to_string)
}

fn list_of<'v>(value: &'v Value, key: &str) -> &'v [Value] {
    value
        .get(key)
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[])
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
            .await?;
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

    /// The channels the app is a member of, by id.
    async fn member_channels(
        &self,
        types: &str,
        only: &[String],
    ) -> Result<Vec<Channel>, GetError> {
        let mut channels = Vec::new();
        let mut cursor: Option<String> = None;
        for _ in 0..MAX_PAGES {
            let mut query = vec![
                ("types", types.to_string()),
                ("exclude_archived", "true".to_string()),
                ("limit", PAGE.to_string()),
            ];
            if let Some(c) = &cursor {
                query.push(("cursor", c.clone()));
            }
            let value = self.call("conversations.list", &query).await?;
            channels.extend(
                list_of(&value, "channels")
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
                break;
            }
        }
        channels.sort_by(|a, b| a.id.cmp(&b.id));
        channels.dedup_by(|a, b| a.id == b.id);
        Ok(channels)
    }

    /// One page of the listing: one `conversations.history` page of one channel.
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
                Cursor {
                    started: self.http.now_unix() - SKEW_S,
                    team: self.team().await?,
                    oldest: since.map(|since| {
                        let from = since.floor() as i64 - LOOKBACK_S;
                        format!("{}.000000", from - from.rem_euclid(DAY_S))
                    }),
                    queue: self.member_channels(&types, &only).await?,
                    ..Cursor::default()
                }
            }
        };
        let mode = cursor.oldest.as_ref().map(|_| PageMode::Delta);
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
            let value = self.call("conversations.history", &query).await?;
            let team = cursor.team.clone();
            for message in list_of(&value, "messages") {
                if let Some(deleted) = item_v2::deleted_ts(message) {
                    removed.push(item_v2::thread_key(&team, &channel.id, &deleted));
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
        let done = cursor.queue.is_empty();
        let mut page = ItemsPage::new(
            items,
            (!done).then(|| encode(&cursor)),
            // A delta page names only what changed: absence means nothing.
            if mode.is_some() {
                Listing::Feed
            } else {
                Listing::Full
            },
        );
        page.mode = mode;
        page.removed = removed;
        page.state = done.then(|| ts_text(cursor.started));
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
    ) -> Result<(Vec<Value>, bool), GetError> {
        let mut messages = Vec::new();
        let mut cursor: Option<String> = None;
        for _ in 0..MAX_PAGES {
            let mut page_query = query.clone();
            page_query.push(("limit", PAGE.to_string()));
            if let Some(c) = &cursor {
                page_query.push(("cursor", c.clone()));
            }
            let value = self.call(method, &page_query).await?;
            messages.extend(list_of(&value, "messages").iter().cloned());
            cursor = next_cursor(&value);
            if cursor.is_none() {
                return Ok((messages, false));
            }
        }
        Ok((messages, true))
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
        let (item, truncated) = if kind == "thread" {
            let (messages, truncated) = self
                .messages(
                    "conversations.replies",
                    vec![("channel", channel.id.clone()), ("ts", rest.to_string())],
                )
                .await?;
            (
                item_v2::thread_item(&team, channel, &messages),
                truncated.then_some(messages.len()),
            )
        } else {
            let start = day_start(rest).ok_or_else(|| {
                failure(GetErrorClass::Permanent, None, format!("{key}: bad day"))
            })?;
            let (messages, truncated) = self
                .messages(
                    "conversations.history",
                    vec![
                        ("channel", channel.id.clone()),
                        ("oldest", format!("{start}.000000")),
                        ("latest", format!("{}.999999", start + DAY_S - 1)),
                        ("inclusive", "true".to_string()),
                    ],
                )
                .await?;
            (
                item_v2::day_item(&team, channel, rest, &messages),
                truncated.then_some(messages.len()),
            )
        };
        Ok(item.map(|mut item| {
            if let Some(read) = truncated {
                item.truncated = Some(crate::item::Truncated {
                    reason: format!("more than {MAX_PAGES} pages"),
                    returned_blocks: read as u64,
                    total_blocks_hint: None,
                });
            }
            item
        }))
    }

    /// Answers per key: an item, `gone` (no longer at Slack, or nothing left in it) or a typed
    /// failure. One bad key never fails the others.
    pub async fn get(&self, keys: &[String]) -> ItemsBatch {
        let mut batch = ItemsBatch::default();
        let mut channels = BTreeMap::new();
        for key in keys {
            match self.get_one(key, &mut channels).await {
                Ok(Some(item)) => batch.items.push(item),
                Ok(None) => batch.gone.push(key.clone()),
                Err(error) if is_gone(&error) => batch.gone.push(key.clone()),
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
    /// users share is dropped from both: an ambiguous match fails closed.
    pub async fn principals(&self, args: &Map<String, Value>) -> Result<ItemsPage, GetError> {
        let mut cursor: Cursor = match text_arg(args, "cursor") {
            Some(text) => decode(&text)?,
            None => {
                let types = text_arg(args, "types").unwrap_or_else(|| "private_channel".into());
                Cursor {
                    team: self.team().await?,
                    queue: self.member_channels(&types, &[]).await?,
                    ..Cursor::default()
                }
            }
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
                    list_of(&value, "members")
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
