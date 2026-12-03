//! Discord as a source: the `list`, `get` and `principals` tools over [`SourceHttp`]. Every
//! response is mapped by `item_v2`; this file only pages and calls. A listing is for one guild
//! (`guild_id`).
//!
//! A listing is a queue of reads, one API call per page: the guild's active threads, then for
//! each channel its archived public threads and its message history. History is always read
//! oldest first with the `after` snowflake (https://docs.discord.com/developers/resources/message),
//! so a full listing starts at `after=0` and a delta at the snowflake of midnight, 7 days before
//! `since`: every day and thread in that window is listed again and the walk drops unchanged
//! markers. Discord reports no deletions: a deleted message changes its day's or thread's
//! marker, and a deleted thread or emptied day is absent from the weekly full listing.

use super::item_v2::{self, Channel, Guild, Key};
use crate::item::{GetError, GetErrorClass, Item, ItemsBatch, ItemsPage, Listing, PageMode};
use crate::source_http::{failure, is_gone, SourceHttp};
use base64::Engine;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet};

pub(crate) const API: &str = "https://discord.com/api/v10";
/// Keys per get call.
pub(super) const GET_BATCH_MAX: u32 = 20;
/// Messages per history call: Discord's maximum.
const PAGE: usize = 100;
/// The most pages one thread or day reads; past it the item is truncated.
const MAX_PAGES: usize = 50;
const MAX_MEMBER_PAGES: usize = 500;
/// Clock skew allowed between us and Discord when the next `since` is taken.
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
    last: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
enum Work {
    /// The guild's active threads.
    Active,
    /// A channel's archived public threads, newest archived first.
    Archived(String),
    /// A channel's message history.
    History(String),
}

/// The listing's place: kept in the opaque cursor, so the connector holds no state.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct Cursor {
    /// When the listing began, less the skew: the next delta's `since`.
    started: f64,
    guild: String,
    /// The snowflake history starts after (`0` for a full listing).
    from: String,
    delta: bool,
    channels: Vec<Channel>,
    /// Reads still to do, the current one first.
    queue: Vec<Work>,
    /// The current read's place: the last message id, or the archived page's `before`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    place: Option<String>,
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

fn list_of<'v>(value: &'v Value, key: &str) -> &'v [Value] {
    value
        .get(key)
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[])
}

fn text_arg(args: &Map<String, Value>, name: &str) -> Option<String> {
    item_v2::text_of(&Value::Object(args.clone()), name)
}

fn day_start(day: &str) -> Option<i64> {
    chrono::NaiveDate::parse_from_str(day, "%Y-%m-%d")
        .ok()?
        .and_hms_opt(0, 0, 0)
        .map(|dt| dt.and_utc().timestamp())
}

fn bad_key(key: &str) -> GetError {
    failure(
        GetErrorClass::Permanent,
        None,
        format!("{key} is not a Discord key"),
    )
}

impl Source<'_> {
    pub(super) async fn call(
        &self,
        path: &str,
        query: &[(&str, String)],
    ) -> Result<Value, GetError> {
        self.http
            .get_json(&format!("{API}{path}"), query, self.token)
            .await
    }

    async fn guild(&self, id: &str) -> Result<Guild, GetError> {
        let roles = self.call(&format!("/guilds/{id}/roles"), &[]).await?;
        Ok(Guild::from_roles(id, &roles))
    }

    /// The guild's channels that are sources, by id; `only` narrows them.
    async fn channels(&self, guild: &Guild, only: &[String]) -> Result<Vec<Channel>, GetError> {
        let value = self
            .call(&format!("/guilds/{}/channels", guild.id), &[])
            .await?;
        let mut channels: Vec<Channel> = value
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|c| Channel::from_discord(c, guild))
            .filter(|c| only.is_empty() || only.contains(&c.id))
            .collect();
        channels.sort_by(|a, b| item_v2::id_order(&a.id, &b.id));
        channels.dedup_by(|a, b| a.id == b.id);
        Ok(channels)
    }

    fn thread_entries(guild: &str, channels: &[Channel], threads: &[Value]) -> Vec<Item> {
        threads
            .iter()
            .filter(|t| item_v2::is_thread(t))
            .filter_map(|t| {
                let parent = item_v2::text_of(t, "parent_id")?;
                let parent = channels.iter().find(|c| c.id == parent)?;
                item_v2::thread_entry(guild, parent, t)
            })
            .collect()
    }

    /// One page of the listing: one API call.
    pub async fn list(&self, args: &Map<String, Value>) -> Result<ItemsPage, GetError> {
        let since = text_arg(args, "since")
            .map(|s| {
                s.parse::<f64>().map_err(|_| {
                    failure(
                        GetErrorClass::Permanent,
                        None,
                        format!("since {s:?} is not Unix seconds"),
                    )
                })
            })
            .transpose()?;
        let mut cursor: Cursor = match text_arg(args, "cursor") {
            Some(text) => decode(&text)?,
            None => {
                let guild_id = text_arg(args, "guild_id").ok_or_else(|| {
                    failure(GetErrorClass::Permanent, None, "list needs guild_id".into())
                })?;
                let only: Vec<String> = match args.get("channels") {
                    Some(Value::Array(ids)) => ids
                        .iter()
                        .filter_map(|v| item_v2::text_of(&json!({"v": v}), "v"))
                        .collect(),
                    Some(Value::String(ids)) => ids
                        .split(',')
                        .map(|s| s.trim().to_string())
                        .filter(|s| !s.is_empty())
                        .collect(),
                    _ => Vec::new(),
                };
                let guild = self.guild(&guild_id).await?;
                let channels = self.channels(&guild, &only).await?;
                let mut queue = vec![Work::Active];
                for channel in &channels {
                    queue.push(Work::Archived(channel.id.clone()));
                    if channel.has_history() {
                        queue.push(Work::History(channel.id.clone()));
                    }
                }
                let from = since.map_or(0, |since| {
                    let from = since.floor() as i64 - LOOKBACK_S;
                    item_v2::snowflake_at(from - from.rem_euclid(DAY_S))
                });
                Cursor {
                    started: self.http.now_unix() - SKEW_S,
                    guild: guild_id,
                    from: from.to_string(),
                    delta: since.is_some(),
                    channels,
                    queue,
                    place: None,
                    open: None,
                }
            }
        };
        let mut items: Vec<Item> = Vec::new();
        if let Some(work) = cursor.queue.first().cloned() {
            let guild = cursor.guild.clone();
            let finished = match work {
                Work::Active => {
                    let value = self
                        .call(&format!("/guilds/{guild}/threads/active"), &[])
                        .await?;
                    items =
                        Self::thread_entries(&guild, &cursor.channels, list_of(&value, "threads"));
                    true
                }
                Work::Archived(channel) => {
                    let mut query = vec![("limit", PAGE.to_string())];
                    if let Some(before) = &cursor.place {
                        query.push(("before", before.clone()));
                    }
                    let value = self
                        .call(
                            &format!("/channels/{channel}/threads/archived/public"),
                            &query,
                        )
                        .await?;
                    let threads = list_of(&value, "threads");
                    items = Self::thread_entries(&guild, &cursor.channels, threads);
                    let oldest = threads
                        .last()
                        .and_then(|t| t.pointer("/thread_metadata/archive_timestamp"))
                        .and_then(Value::as_str)
                        .map(str::to_string);
                    // Newest archived first: a delta stops once a page reaches back past its start.
                    let reached = cursor.delta
                        && oldest
                            .as_deref()
                            .and_then(|t| chrono::DateTime::parse_from_rfc3339(t).ok())
                            .zip(item_v2::snowflake_ms(&cursor.from))
                            .is_some_and(|(at, from)| at.timestamp_millis() < from);
                    let more = value.get("has_more").and_then(Value::as_bool) == Some(true);
                    cursor.place = if more && !reached { oldest } else { None };
                    cursor.place.is_none()
                }
                Work::History(channel_id) => {
                    let channel = cursor
                        .channels
                        .iter()
                        .find(|c| c.id == channel_id)
                        .cloned()
                        .ok_or_else(|| bad_key(&channel_id))?;
                    let after = cursor.place.clone().unwrap_or_else(|| cursor.from.clone());
                    let value = self
                        .call(
                            &format!("/channels/{channel_id}/messages"),
                            &[("limit", PAGE.to_string()), ("after", after)],
                        )
                        .await?;
                    let mut messages: Vec<&Value> =
                        value.as_array().into_iter().flatten().collect();
                    messages.sort_by(|a, b| {
                        item_v2::id_order(
                            &item_v2::id(a).unwrap_or_default(),
                            &item_v2::id(b).unwrap_or_default(),
                        )
                    });
                    for message in &messages {
                        if !item_v2::day_message(message) {
                            continue;
                        }
                        let Some(day) =
                            item_v2::id(message).and_then(|id| item_v2::snowflake_day(&id))
                        else {
                            continue;
                        };
                        if cursor.open.as_ref().is_some_and(|open| open.day != day) {
                            if let Some(open) = cursor.open.take() {
                                items.push(item_v2::day_entry(
                                    &guild, &channel, &open.day, open.count, open.last,
                                ));
                            }
                        }
                        let open = cursor.open.get_or_insert_with(|| OpenDay {
                            day,
                            ..OpenDay::default()
                        });
                        open.count += 1;
                        open.last = open.last.max(item_v2::change_micros(message));
                    }
                    let full = messages.len() >= PAGE;
                    if full {
                        cursor.place = messages.last().and_then(|m| item_v2::id(m));
                    } else if let Some(open) = cursor.open.take() {
                        items.push(item_v2::day_entry(
                            &guild, &channel, &open.day, open.count, open.last,
                        ));
                    }
                    !full || cursor.place.is_none()
                }
            };
            if finished {
                cursor.queue.remove(0);
                cursor.place = None;
            }
        }
        let done = cursor.queue.is_empty();
        let mut page = ItemsPage::new(
            items,
            (!done).then(|| encode(&cursor)),
            // A delta page names only what changed: absence means nothing.
            if cursor.delta {
                Listing::Feed
            } else {
                Listing::Full
            },
        );
        page.mode = cursor.delta.then_some(PageMode::Delta);
        page.state = done.then(|| format!("{:.6}", cursor.started));
        Ok(page)
    }

    /// One channel as a source (its readers included), or `gone`.
    async fn channel(&self, guild: &Guild, id: &str) -> Result<Channel, GetError> {
        let value = self.call(&format!("/channels/{id}"), &[]).await?;
        Channel::from_discord(&value, guild).ok_or_else(|| {
            failure(
                GetErrorClass::Permanent,
                Some(crate::source_http::GONE),
                format!("{id} is not a text, announcement or forum channel"),
            )
        })
    }

    /// Messages oldest first from `after`, up to `until` (a snowflake) when given.
    async fn messages(
        &self,
        channel: &str,
        mut after: String,
        until: Option<u64>,
    ) -> Result<(Vec<Value>, bool), GetError> {
        let mut out = Vec::new();
        for _ in 0..MAX_PAGES {
            let value = self
                .call(
                    &format!("/channels/{channel}/messages"),
                    &[("limit", PAGE.to_string()), ("after", after.clone())],
                )
                .await?;
            let mut page: Vec<Value> = value.as_array().cloned().unwrap_or_default();
            page.sort_by(|a, b| {
                item_v2::id_order(
                    &item_v2::id(a).unwrap_or_default(),
                    &item_v2::id(b).unwrap_or_default(),
                )
            });
            let full = page.len() >= PAGE;
            let last = page.last().and_then(item_v2::id);
            let past = until.is_some_and(|u| {
                last.as_deref()
                    .is_some_and(|l| l.parse::<u64>().is_ok_and(|l| l >= u))
            });
            out.extend(page);
            match last {
                Some(last) if full && !past => after = last,
                _ => return Ok((out, false)),
            }
        }
        Ok((out, true))
    }

    async fn get_one(
        &self,
        key: &str,
        guilds: &mut BTreeMap<String, Guild>,
    ) -> Result<Option<Item>, GetError> {
        let parsed = item_v2::parse_key(key).ok_or_else(|| bad_key(key))?;
        let guild_id = match &parsed {
            Key::Thread { guild, .. } | Key::Day { guild, .. } => guild.to_string(),
        };
        if !guilds.contains_key(&guild_id) {
            let guild = self.guild(&guild_id).await?;
            guilds.insert(guild_id.clone(), guild);
        }
        let guild = &guilds[&guild_id];
        let (item, truncated) = match parsed {
            Key::Thread { thread, .. } => {
                let value = self.call(&format!("/channels/{thread}"), &[]).await?;
                let parent_id = item_v2::text_of(&value, "parent_id").ok_or_else(|| {
                    failure(
                        GetErrorClass::Permanent,
                        None,
                        format!("{key}: the thread names no parent"),
                    )
                })?;
                let parent = self.channel(guild, &parent_id).await?;
                let (messages, truncated) = self.messages(thread, "0".into(), None).await?;
                // The starter message has the thread's id: in a forum it is the thread's first
                // message; in a text channel it is the parent's.
                let root = match messages
                    .iter()
                    .find(|m| item_v2::id(m).as_deref() == Some(thread))
                {
                    Some(root) => Some(root.clone()),
                    None => match self
                        .call(&format!("/channels/{parent_id}/messages/{thread}"), &[])
                        .await
                    {
                        Ok(root) => Some(root),
                        Err(error) if is_gone(&error) => None,
                        Err(error) => return Err(error),
                    },
                };
                (
                    item_v2::thread_item(&guild_id, &parent, &value, root.as_ref(), &messages),
                    truncated.then_some(messages.len()),
                )
            }
            Key::Day { channel, day, .. } => {
                let start = day_start(day).ok_or_else(|| {
                    failure(GetErrorClass::Permanent, None, format!("{key}: bad day"))
                })?;
                let channel = self.channel(guild, channel).await?;
                let after = item_v2::snowflake_at(start).saturating_sub(1);
                let end = item_v2::snowflake_at(start + DAY_S);
                let (messages, truncated) = self
                    .messages(&channel.id, after.to_string(), Some(end))
                    .await?;
                (
                    item_v2::day_item(&guild_id, &channel, day, &messages),
                    truncated.then_some(messages.len()),
                )
            }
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

    /// Answers per key: an item, `gone` (no longer at Discord, or nothing left in it) or a typed
    /// failure. One bad key never fails the others.
    pub async fn get(&self, keys: &[String]) -> ItemsBatch {
        let mut batch = ItemsBatch::default();
        let mut guilds = BTreeMap::new();
        for key in keys {
            match self.get_one(key, &mut guilds).await {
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

    /// The source's groups with their members (spec 4.2 item 4): one `principal` entry per role
    /// that a channel's permissions name, whose `fields.members` lists the user ids holding it,
    /// plus one per member user. Discord gives no email, so users carry none and map only when
    /// an Admin confirms them. One page, because a role's members are known only after the whole
    /// member list is read; a guild past `MAX_MEMBER_PAGES` pages fails rather than answer a
    /// short list.
    pub async fn principals(&self, args: &Map<String, Value>) -> Result<ItemsPage, GetError> {
        let guild_id = text_arg(args, "guild_id").ok_or_else(|| {
            failure(
                GetErrorClass::Permanent,
                None,
                "principals needs guild_id".into(),
            )
        })?;
        let guild = self.guild(&guild_id).await?;
        let channels = self.channels(&guild, &[]).await?;
        let mut roles = BTreeSet::new();
        let mut named_users = BTreeSet::new();
        for principal in channels
            .iter()
            .filter_map(|c| (!c.acl.principals.is_empty()).then_some(&c.acl))
            .flat_map(|acl| acl.principals.iter())
        {
            match principal.kind {
                crate::item::PrincipalKind::Group => roles.insert(principal.id.clone()),
                crate::item::PrincipalKind::User => named_users.insert(principal.id.clone()),
                _ => false,
            };
        }
        let mut members: BTreeMap<String, (String, BTreeSet<String>)> = BTreeMap::new();
        let mut after = "0".to_string();
        let mut complete = false;
        for _ in 0..MAX_MEMBER_PAGES {
            let value = self
                .call(
                    &format!("/guilds/{guild_id}/members"),
                    &[("limit", "1000".to_string()), ("after", after.clone())],
                )
                .await?;
            let page = value.as_array().cloned().unwrap_or_default();
            for member in &page {
                let Some(user) = member.get("user") else {
                    continue;
                };
                let Some(id) = item_v2::text_of(user, "id") else {
                    continue;
                };
                if user.get("bot").and_then(Value::as_bool) == Some(true) {
                    continue;
                }
                let name = item_v2::text_of(member, "nick")
                    .or_else(|| item_v2::text_of(user, "global_name"))
                    .or_else(|| item_v2::text_of(user, "username"))
                    .unwrap_or_else(|| id.clone());
                let held: BTreeSet<String> = list_of(member, "roles")
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect();
                members.insert(id, (name, held));
            }
            match page
                .last()
                .and_then(|m| m.pointer("/user/id"))
                .and_then(Value::as_str)
            {
                Some(last) if page.len() >= 1000 => after = last.to_string(),
                _ => {
                    complete = true;
                    break;
                }
            }
        }
        if !complete {
            return Err(failure(
                GetErrorClass::Permanent,
                None,
                format!("more than {MAX_MEMBER_PAGES} pages of members"),
            ));
        }
        let url = format!("https://discord.com/channels/{guild_id}");
        let mut items = Vec::new();
        for role in &roles {
            let held: Vec<&String> = members
                .iter()
                .filter(|(_, (_, roles))| roles.contains(role))
                .map(|(id, _)| id)
                .collect();
            items.push(
                Item::new(
                    format!("discord:{guild_id}:group:{role}"),
                    "principal",
                    url.clone(),
                )
                .with_title(
                    guild
                        .roles
                        .get(role)
                        .cloned()
                        .unwrap_or_else(|| role.clone()),
                )
                .with_fields(json!({
                    "principal_kind": "group",
                    "directory": guild_id,
                    "external_id": role,
                    "members": held,
                })),
            );
        }
        for (id, (name, held)) in &members {
            if !named_users.contains(id) && !roles.iter().any(|r| held.contains(r)) {
                continue;
            }
            items.push(
                Item::new(
                    format!("discord:{guild_id}:user:{id}"),
                    "principal",
                    url.clone(),
                )
                .with_title(name.clone())
                .with_fields(json!({
                    "principal_kind": "user",
                    "directory": guild_id,
                    "external_id": id,
                    "email": null,
                })),
            );
        }
        Ok(ItemsPage::new(items, None, Listing::Full))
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
    fn cursors_round_trip_and_days_cut_at_midnight() {
        let cursor = Cursor {
            started: 5.0,
            guild: "1".into(),
            from: "0".into(),
            delta: false,
            channels: Vec::new(),
            queue: vec![Work::Active, Work::History("2".into())],
            place: Some("9".into()),
            open: None,
        };
        let back: Cursor = decode(&encode(&cursor)).unwrap();
        assert_eq!(
            (back.started, back.guild.as_str(), back.queue.len()),
            (5.0, "1", 2)
        );
        assert!(decode::<Cursor>("not-a-cursor").is_err());
        assert_eq!(day_start("2023-11-14"), Some(1_699_920_000));
    }
}
