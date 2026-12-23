//! Discord as a source: the `list`, `get` and `principals` tools over [`SourceHttp`]. Every
//! response is mapped by `item_v2`; this file only pages and calls. A listing is for one guild
//! (`guild_id`).
//!
//! A listing is a queue of reads, one API call per page: the guild's active threads, then for
//! each channel its archived public threads, its archived private threads (all of them for a
//! moderator, else the bot's own) and its message history. History is always read
//! oldest first with the `after` snowflake (https://docs.discord.com/developers/resources/message),
//! so a full listing starts at `after=0` and a delta at the snowflake of midnight, 7 days before
//! `since`: every day and thread in that window is listed again and the walk drops unchanged
//! markers. Discord reports no deletions: a deleted message changes its day's or thread's marker,
//! and a deleted thread or emptied day answers `gone` or is absent from a full listing.
//!
//! Absence: Discord leaves out what the bot may not see without saying so, so a listing is `full`
//! only when it names its `channels`, all of them are there and the bot sees all their private
//! threads; any other is a `feed`. A channel that could not be read whole ends either partial.
//! `gone` needs the same proof: the server answered, the history is readable and the item is not
//! in it. Without the Message Content intent every text is blank, so nothing is listed or read.

use super::item_v2::{self, Channel, Guild, Key};
use crate::item::{GetError, GetErrorClass, Item, ItemsBatch, ItemsPage, Listing, PageMode};
use crate::source_http::{cut_short, failed_page, failure, is_gone, listed, SourceHttp, Unread};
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
/// The archived-thread routes (https://docs.discord.com/developers/resources/channel): the first
/// needs Read Message History, the second Manage Threads too, the third neither moderator right
/// nor an early stop, since it is ordered by thread id.
const PUBLIC: &str = "threads/archived/public";
const PRIVATE: &str = "threads/archived/private";
const JOINED: &str = "users/@me/threads/archived/private";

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
    /// The threads that became active while the listing read the archives.
    Reopened,
    /// A channel's archived public threads, newest archived first.
    Archived(String),
    /// A channel's archived private threads, newest archived first; moderators only.
    Private(String),
    /// The archived private threads the bot is in, newest first.
    Joined(String),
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
    /// The listing names everything in its scope: a missing key was deleted.
    #[serde(default)]
    full: bool,
    /// How many channels the listing covers, and those it could not read whole.
    #[serde(default)]
    parts: usize,
    #[serde(default)]
    unread: Unread,
    /// Whether the app may read message text, once a blank message made the listing ask.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    content: Option<bool>,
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

/// A read's entries, and the place of its next page.
type Read = (Vec<Item>, Option<String>);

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

/// Discord's codes for an unknown channel (a thread is one), server and message
/// (https://docs.discord.com/developers/topics/opcodes-and-status-codes).
const UNKNOWN: [i64; 3] = [10003, 10004, 10008];

/// `GetError.code` of a read whose texts Discord blanked.
const CONTENT_HIDDEN: &str = "message_content_hidden";

fn hidden_content() -> GetError {
    failure(
        GetErrorClass::Permanent,
        Some(CONTENT_HIDDEN),
        "the app does not have the Message Content intent, so every text is blank".into(),
    )
}

impl Source<'_> {
    pub(super) async fn call(
        &self,
        path: &str,
        query: &[(&str, String)],
    ) -> Result<Value, GetError> {
        let answer = self
            .http
            .ask_json(&format!("{API}{path}"), query, self.token)
            .await;
        // Discord says what it does not know. A 404 that does not is not its word for it.
        answer.map_err(|refused| {
            if is_gone(&refused.error) && !refused.code.is_some_and(|c| UNKNOWN.contains(&c)) {
                return failure(GetErrorClass::Transient, None, refused.error.to_string());
            }
            refused.error
        })
    }

    /// A read of the guild itself. A 404 does not say whether the guild was deleted or the bot
    /// removed, so it is never `gone`.
    async fn guild_call(&self, id: &str, path: &str) -> Result<Value, GetError> {
        self.call(&format!("/guilds/{id}/{path}"), &[])
            .await
            .map_err(|error| match is_gone(&error) {
                true => failure(
                    GetErrorClass::Permanent,
                    Some("guild_not_found"),
                    format!("server {id}: the bot is not in it, or it no longer exists"),
                ),
                false => error,
            })
    }

    async fn guild(&self, id: &str) -> Result<Guild, GetError> {
        let roles = self.guild_call(id, "roles").await?;
        Ok(Guild::from_roles(id, &roles))
    }

    /// Fails when `messages` hold a blank one because the app may not read message text. Asks
    /// Discord only then, once per call.
    async fn check_content(
        &self,
        messages: &[&Value],
        allowed: &mut Option<bool>,
    ) -> Result<(), GetError> {
        if !messages.iter().any(|m| item_v2::is_blank(m)) {
            return Ok(());
        }
        if allowed.is_none() {
            let application = self.call("/applications/@me", &[]).await?;
            *allowed = Some(item_v2::reads_content(&application));
        }
        match allowed {
            Some(true) => Ok(()),
            _ => Err(hidden_content()),
        }
    }

    /// One page of a channel's archived threads; `kind` is the end of the route.
    async fn archive(
        &self,
        channel: &str,
        kind: &str,
        before: Option<&String>,
    ) -> Result<Value, GetError> {
        let mut query = vec![("limit", PAGE.to_string())];
        if let Some(before) = before {
            query.push(("before", before.clone()));
        }
        self.call(&format!("/channels/{channel}/{kind}"), &query)
            .await
    }

    /// Whether the bot sees every private thread of these channels, not only those it is in.
    async fn sees_private_threads(&self, channels: &[Channel]) -> Result<bool, GetError> {
        for channel in channels.iter().filter(|c| c.has_private_threads()) {
            match self.archive(&channel.id, PRIVATE, None).await {
                Ok(_) => {}
                Err(error) if Unread::is_part(&error) => return Ok(false),
                Err(error) => return Err(error),
            }
        }
        Ok(true)
    }

    /// The guild's channels that are sources, by id; `only` narrows them.
    async fn channels(&self, guild: &Guild, only: &[String]) -> Result<Vec<Channel>, GetError> {
        let value = self.guild_call(&guild.id, "channels").await?;
        let mut channels: Vec<Channel> = listed(Some(&value), "channels")?
            .iter()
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

    /// Where a listing begins: the channels it covers and the reads it needs.
    async fn start(
        &self,
        guild_id: String,
        only: &[String],
        since: Option<f64>,
    ) -> Result<Cursor, GetError> {
        let started = self.http.now_unix() - SKEW_S;
        let guild = self.guild(&guild_id).await?;
        let channels = self.channels(&guild, only).await?;
        let missing: BTreeSet<&String> = only
            .iter()
            .filter(|id| channels.iter().all(|c| c.id != **id))
            .collect();
        let parts = channels.len() + missing.len();
        let full = since.is_none()
            && !only.is_empty()
            && missing.is_empty()
            && self.sees_private_threads(&channels).await?;
        let mut unread = Unread::default();
        for id in missing {
            let message = format!("{id}: the bot cannot view this channel, or it no longer exists");
            unread.add(
                id,
                failure(
                    GetErrorClass::Permanent,
                    Some("channel_not_listed"),
                    message,
                ),
            );
        }
        let mut queue = vec![Work::Active];
        for channel in &channels {
            queue.push(Work::Archived(channel.id.clone()));
            if channel.has_private_threads() {
                queue.push(Work::Private(channel.id.clone()));
            }
            if channel.has_history() {
                queue.push(Work::History(channel.id.clone()));
            }
        }
        if full {
            queue.push(Work::Reopened);
        }
        let from = since.map_or(0, |since| {
            let from = since.floor() as i64 - LOOKBACK_S;
            item_v2::snowflake_at(from - from.rem_euclid(DAY_S))
        });
        Ok(Cursor {
            started,
            guild: guild_id,
            from: from.to_string(),
            delta: since.is_some(),
            full,
            parts,
            unread,
            content: None,
            channels,
            queue,
            place: None,
            open: None,
        })
    }

    /// One page of the listing: one API call. What Discord refuses is in the page; an `Err` is
    /// the caller's own bad argument.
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
                match self.start(guild_id, &only, since).await {
                    Ok(cursor) => cursor,
                    Err(error) => return Ok(failed_page(Vec::new(), Listing::Feed, error)),
                }
            }
        };
        // A delta page names only what changed: absence means nothing.
        let listing = if cursor.full {
            Listing::Full
        } else {
            Listing::Feed
        };
        let mode = cursor.delta.then_some(PageMode::Delta);
        let items = match self.step(&mut cursor).await {
            Ok(items) => items,
            Err(error) => {
                let mut page = failed_page(Vec::new(), listing, error);
                page.mode = mode;
                return Ok(page);
            }
        };
        let mut page = if cursor.queue.is_empty() {
            let started = cursor.started;
            let mut page = cursor.unread.end(items, listing, cursor.parts);
            // Only a listing that read everything moves the delta on.
            page.state = page.proves_end().then(|| format!("{started:.6}"));
            page
        } else {
            ItemsPage::new(items, Some(encode(&cursor)), listing)
        };
        page.mode = mode;
        Ok(page)
    }

    /// The first read of the queue: its entries, with the cursor moved past it. A channel that
    /// refuses the read joins `unread` and the listing goes on.
    async fn step(&self, cursor: &mut Cursor) -> Result<Vec<Item>, GetError> {
        let Some(work) = cursor.queue.first().cloned() else {
            return Ok(Vec::new());
        };
        let part = match &work {
            Work::Active | Work::Reopened => None,
            Work::Archived(id) | Work::Private(id) | Work::Joined(id) | Work::History(id) => {
                Some(id.clone())
            }
        };
        let read = match &work {
            Work::Active | Work::Reopened => self.active(cursor, &work).await,
            Work::Archived(id) => self.archived(cursor, id, PUBLIC).await,
            Work::Private(id) => self.archived(cursor, id, PRIVATE).await,
            Work::Joined(id) => self.archived(cursor, id, JOINED).await,
            Work::History(id) => self.history(cursor, id).await,
        };
        let (items, next) = match (read, part) {
            (Ok(read), _) => read,
            // The intent is the app's, not the channel's: nothing else would read either.
            (Err(error), Some(part))
                if Unread::is_part(&error) && error.code.as_deref() != Some(CONTENT_HIDDEN) =>
            {
                cursor.open = None;
                if matches!(work, Work::Private(_)) && !cursor.full {
                    // Not a moderator here: only the threads the bot is in are visible.
                    cursor.queue[0] = Work::Joined(part);
                    cursor.place = None;
                    return Ok(Vec::new());
                }
                cursor.unread.add(&part, error);
                (Vec::new(), None)
            }
            (Err(error), _) => return Err(error),
        };
        if next.is_none() {
            cursor.queue.remove(0);
        }
        cursor.place = next;
        Ok(items)
    }

    async fn active(&self, cursor: &Cursor, work: &Work) -> Result<Read, GetError> {
        let value = self.guild_call(&cursor.guild, "threads/active").await?;
        let mut threads = listed(value.get("threads"), "threads")?.to_vec();
        if matches!(work, Work::Reopened) {
            let started = (cursor.started * 1000.0) as i64;
            threads.retain(|t| !item_v2::archive_change_ms(t).is_some_and(|at| at < started));
        }
        let items = Self::thread_entries(&cursor.guild, &cursor.channels, &threads);
        Ok((items, None))
    }

    async fn archived(
        &self,
        cursor: &mut Cursor,
        channel: &str,
        route: &str,
    ) -> Result<Read, GetError> {
        let value = self.archive(channel, route, cursor.place.as_ref()).await?;
        let threads = listed(value.get("threads"), "threads")?;
        let items = Self::thread_entries(&cursor.guild, &cursor.channels, threads);
        if value.get("has_more").and_then(Value::as_bool) != Some(true) {
            return Ok((items, None));
        }
        let last = threads.last();
        // Newest archived first: a delta stops once a page reaches back past its start.
        let reached = cursor.delta
            && route != JOINED
            && last
                .and_then(item_v2::archive_change_ms)
                .zip(item_v2::snowflake_ms(&cursor.from))
                .is_some_and(|(at, from)| at < from);
        if reached {
            return Ok((items, None));
        }
        let next = last.and_then(|t| match route {
            JOINED => item_v2::id(t),
            _ => t
                .pointer("/thread_metadata/archive_timestamp")
                .and_then(Value::as_str)
                .map(str::to_string),
        });
        if next.is_none() {
            let message = format!("{channel}: more archived threads, but no place to go on from");
            cursor.unread.add(
                channel,
                failure(GetErrorClass::Permanent, Some("no_next_page"), message),
            );
        }
        Ok((items, next))
    }

    async fn history(&self, cursor: &mut Cursor, channel_id: &str) -> Result<Read, GetError> {
        let channel = cursor
            .channels
            .iter()
            .find(|c| c.id == channel_id)
            .cloned()
            .ok_or_else(|| bad_key(channel_id))?;
        let after = cursor.place.clone().unwrap_or_else(|| cursor.from.clone());
        let value = self
            .call(
                &format!("/channels/{channel_id}/messages"),
                &[("limit", PAGE.to_string()), ("after", after)],
            )
            .await?;
        let mut messages: Vec<&Value> = listed(Some(&value), "messages")?.iter().collect();
        self.check_content(&messages, &mut cursor.content).await?;
        messages.sort_by(|a, b| {
            item_v2::id_order(
                &item_v2::id(a).unwrap_or_default(),
                &item_v2::id(b).unwrap_or_default(),
            )
        });
        let guild = cursor.guild.clone();
        let mut items = Vec::new();
        for message in &messages {
            if !item_v2::day_message(message) {
                continue;
            }
            let Some(day) = item_v2::id(message).and_then(|id| item_v2::snowflake_day(&id)) else {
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
        let next = (messages.len() >= PAGE)
            .then(|| messages.last().and_then(|m| item_v2::id(m)))
            .flatten();
        if next.is_none() {
            if let Some(open) = cursor.open.take() {
                items.push(item_v2::day_entry(
                    &guild, &channel, &open.day, open.count, open.last,
                ));
            }
        }
        Ok((items, next))
    }

    /// One channel as a source (its readers included); `gone` when Discord does not know it.
    async fn channel(&self, guild: &Guild, id: &str) -> Result<Channel, GetError> {
        let value = self.call(&format!("/channels/{id}"), &[]).await?;
        Channel::from_discord(&value, guild).ok_or_else(|| {
            failure(
                GetErrorClass::Permanent,
                // It is there, so nothing in it is known to be deleted.
                Some("channel_unsupported"),
                format!("{id} is not a text, announcement, forum or media channel"),
            )
        })
    }

    /// Whether nothing in a read means nothing is there. Without Read Message History Discord
    /// answers a history with no messages, but refuses the archived threads.
    async fn check_history(&self, channel: &str) -> Result<(), GetError> {
        let value = self.archive(channel, PUBLIC, None).await?;
        listed(value.get("threads"), "threads").map(|_| ())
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
            let mut page = listed(Some(&value), "messages")?.to_vec();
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
        content: &mut Option<bool>,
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
        let (item, place, truncated) = match parsed {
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
                let read: Vec<&Value> = root.iter().chain(&messages).collect();
                self.check_content(&read, content).await?;
                (
                    item_v2::thread_item(&guild_id, &parent, &value, root.as_ref(), &messages),
                    parent.id,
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
                self.check_content(&messages.iter().collect::<Vec<_>>(), content)
                    .await?;
                (
                    item_v2::day_item(&guild_id, &channel, day, &messages),
                    channel.id,
                    truncated.then_some(messages.len()),
                )
            }
        };
        if item.is_none() {
            if truncated.is_some() {
                return Err(cut_short(key));
            }
            self.check_history(&place).await?;
        }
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

    /// Answers per key: an item, `gone` (the server answered and nothing is left of the item) or a
    /// typed failure. One bad key never fails the others.
    pub async fn get(&self, keys: &[String]) -> ItemsBatch {
        let mut batch = ItemsBatch::default();
        let mut guilds = BTreeMap::new();
        let mut content = None;
        for key in keys {
            match self.get_one(key, &mut guilds, &mut content).await {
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
    /// short list. An `Err` is the caller's own bad argument, as in `list`.
    pub async fn principals(&self, args: &Map<String, Value>) -> Result<ItemsPage, GetError> {
        let guild_id = text_arg(args, "guild_id").ok_or_else(|| {
            failure(
                GetErrorClass::Permanent,
                None,
                "principals needs guild_id".into(),
            )
        })?;
        Ok(self
            .principals_page(guild_id)
            .await
            .unwrap_or_else(|error| failed_page(Vec::new(), Listing::Full, error)))
    }

    async fn principals_page(&self, guild_id: String) -> Result<ItemsPage, GetError> {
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
    use crate::item::{StopReason, Walk, WalkEnd, WalkStep};
    use crate::source_http::{Exchange, Recording};

    const NOW: f64 = 1_764_700_000.0;

    fn ex(path: &str, query: Value, status: u16, body: Value) -> Exchange {
        Exchange {
            method: "GET".into(),
            url: format!("{API}{path}"),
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

    const G: &str = "100";
    const T: &str = "1445271594598400000";
    const DAY_300: &str = "discord:100:300:day:2025-12-02";
    const DAY_301: &str = "discord:100:301:day:2025-12-02";

    fn roles() -> Exchange {
        let everyone = json!([{"id": G, "name": "@everyone", "permissions": "66560"}]);
        ex("/guilds/100/roles", json!({}), 200, everyone)
    }

    fn channel(id: &str) -> Value {
        json!({"id": id, "type": 0, "name": id, "permission_overwrites": []})
    }

    fn channels(ids: &[&str]) -> Exchange {
        let all = ids.iter().map(|id| channel(id)).collect();
        ex("/guilds/100/channels", json!({}), 200, Value::Array(all))
    }

    fn threads(threads: Value) -> Value {
        json!({"threads": threads, "members": [], "has_more": false})
    }

    fn active(all: Value) -> Exchange {
        ex("/guilds/100/threads/active", json!({}), 200, threads(all))
    }

    fn refused() -> Value {
        json!({"message": "Missing Access", "code": 50001})
    }

    /// One archived-thread route of a channel, empty or refused.
    fn archive(channel: &str, route: &str, status: u16) -> Exchange {
        let body = match status {
            200 => threads(json!([])),
            _ => refused(),
        };
        let path = format!("/channels/{channel}/{route}");
        ex(&path, json!({"limit": "100"}), status, body)
    }

    fn messages(channel: &str, body: Value) -> Exchange {
        let query = json!({"limit": "100", "after": "0"});
        ex(&format!("/channels/{channel}/messages"), query, 200, body)
    }

    fn message(text: &str) -> Value {
        json!([{"id": T, "type": 0, "content": text, "timestamp": "2025-12-02T10:00:00.000000+00:00",
            "edited_timestamp": null, "author": {"id": "1", "username": "a"}, "attachments": [],
            "mentions": []}])
    }

    fn application(flags: u64) -> Exchange {
        ex(
            "/applications/@me",
            json!({}),
            200,
            json!({"id": "1", "flags": flags}),
        )
    }

    /// A channel whose every route answers, to a moderator, with one message.
    fn whole(channel: &str) -> Vec<Exchange> {
        vec![
            archive(channel, PUBLIC, 200),
            archive(channel, PRIVATE, 200),
            messages(channel, message("hi")),
        ]
    }

    fn server(ids: &[&str], reads: Vec<Vec<Exchange>>) -> SourceHttp {
        let mut all = vec![roles(), channels(ids), active(json!([]))];
        all.extend(reads.into_iter().flatten());
        http(all)
    }

    #[tokio::test]
    async fn only_named_channels_read_whole_make_a_complete_listing() {
        let http = server(&["300"], vec![whole("300")]);
        // Discord leaves out a channel the bot cannot view, so a whole server proves nothing.
        let (end, keys, page) = walk(&http, json!({"guild_id": G})).await;
        assert_eq!(
            (end.stop_reason, end.complete),
            (StopReason::Exhausted, false)
        );
        assert_eq!(keys, [DAY_300]);
        assert!(page.state.is_some(), "a feed still moves its delta on");

        let (end, keys, page) = walk(&http, json!({"guild_id": G, "channels": ["300"]})).await;
        assert!(end.complete && page.state.is_some());
        assert_eq!(keys, [DAY_300]);

        let args = json!({"guild_id": G, "channels": ["300", "301"]});
        let (end, keys, page) = walk(&http, args).await;
        assert_eq!((end.stop_reason, end.complete), (StopReason::Limit, false));
        assert_eq!(keys, [DAY_300], "the lost channel does not cost the other");
        assert_eq!(page.state, None);
    }

    #[tokio::test]
    async fn a_refused_channel_costs_only_itself() {
        // No Read Message History in 300: the archives refuse and the history looks empty.
        let unreadable = || {
            vec![
                archive("300", PUBLIC, 403),
                archive("300", PRIVATE, 403),
                archive("300", JOINED, 403),
                messages("300", json!([])),
            ]
        };
        let http = server(&["300", "301"], vec![unreadable(), whole("301")]);
        for args in [
            json!({"guild_id": G}),
            json!({"guild_id": G, "channels": ["300", "301"]}),
        ] {
            let (end, keys, page) = walk(&http, args).await;
            assert_eq!((end.stop_reason, end.complete), (StopReason::Limit, false));
            assert_eq!((keys.as_slice(), page.state), (&[DAY_301.into()][..], None));
        }
        let http = server(&["300"], vec![unreadable()]);
        let (end, _, page) = walk(&http, json!({"guild_id": G})).await;
        assert_eq!(end.stop_reason, StopReason::Error, "nothing was readable");
        assert_eq!(page.error.unwrap().class, GetErrorClass::Permanent);
    }

    #[tokio::test]
    async fn archived_private_threads_are_listed() {
        let thread = json!([{"id": T, "type": 12, "name": "p", "parent_id": "300", "message_count": 1,
            "last_message_id": T, "thread_metadata": {"archive_timestamp": "2025-12-02T10:00:00+00:00"}}]);
        let key = format!("discord:{G}:thread:{T}");
        let named = json!({"guild_id": G, "channels": ["300"]});
        let mut all = archive("300", PRIVATE, 200);
        all.body = threads(thread.clone());
        let moderator = server(
            &["300"],
            vec![vec![
                archive("300", PUBLIC, 200),
                all,
                messages("300", json!([])),
            ]],
        );
        let (end, keys, _) = walk(&moderator, named.clone()).await;
        assert!(end.complete);
        assert_eq!(keys, std::slice::from_ref(&key));

        // Without Manage Threads the bot sees only its own, so a missing one proves nothing.
        let mut own = archive("300", JOINED, 200);
        own.body = threads(thread);
        let member = server(
            &["300"],
            vec![vec![
                archive("300", PUBLIC, 200),
                archive("300", PRIVATE, 403),
                own,
                messages("300", json!([])),
            ]],
        );
        let (end, keys, page) = walk(&member, named).await;
        assert_eq!(
            (end.stop_reason, end.complete),
            (StopReason::Exhausted, false)
        );
        assert_eq!(keys, [key]);
        assert!(page.state.is_some());
    }

    #[tokio::test]
    async fn a_thread_reopened_during_the_walk_is_not_missed() {
        let reopened = json!([{"id": T, "type": 11, "name": "t", "parent_id": "300", "message_count": 1,
            "last_message_id": T, "thread_metadata": {"archive_timestamp": "2025-12-02T18:26:40+00:00"}}]);
        let mut all = vec![roles(), channels(&["300"]), active(json!([]))];
        all.push(active(reopened));
        all.extend(whole("300"));
        let (end, keys, _) = walk(&http(all), json!({"guild_id": G, "channels": ["300"]})).await;
        assert!(end.complete);
        assert_eq!(
            keys,
            [DAY_300.to_string(), format!("discord:{G}:thread:{T}")]
        );
    }

    #[tokio::test]
    async fn more_threads_with_no_place_to_go_on_from_end_partial() {
        let mut cut = archive("300", PUBLIC, 200);
        cut.body["has_more"] = json!(true);
        let reads = vec![
            cut,
            archive("300", PRIVATE, 200),
            messages("300", message("hi")),
        ];
        let http = server(&["300", "301"], vec![reads, whole("301")]);
        let (end, keys, page) = walk(&http, json!({"guild_id": G})).await;
        assert_eq!(end.stop_reason, StopReason::Limit);
        assert_eq!((keys.len(), page.state), (2, None));
    }

    #[tokio::test]
    async fn blank_text_without_the_intent_stops_the_listing() {
        let reads = |flags: u64| {
            vec![
                archive("300", PUBLIC, 200),
                archive("300", PRIVATE, 200),
                messages("300", message("")),
                application(flags),
            ]
        };
        let (end, keys, page) = walk(
            &server(&["300"], vec![reads(0)]),
            json!({"guild_id": G, "channels": ["300"]}),
        )
        .await;
        assert_eq!(end.stop_reason, StopReason::Error);
        assert_eq!(code(page.error.as_ref().unwrap()), Some(CONTENT_HIDDEN));
        assert!(keys.is_empty());
        // With the intent a blank message is only a message with nothing to show.
        for flags in [1 << 18, 1 << 19] {
            let http = server(&["300"], vec![reads(flags)]);
            let (end, _, _) = walk(&http, json!({"guild_id": G, "channels": ["300"]})).await;
            assert!(end.complete);
        }
    }

    #[tokio::test]
    async fn a_refused_login_and_a_rate_limit_are_typed_pages() {
        let args = json!({"guild_id": G});
        let mut login = roles();
        login.status = 401;
        let login = http(vec![login]);
        let (end, _, page) = walk(&login, args.clone()).await;
        assert_eq!((end.stop_reason, page.error), (StopReason::Auth, None));

        let mut limited = archive("300", PUBLIC, 429);
        limited.retry_after = Some(45);
        let http = http(vec![
            roles(),
            channels(&["300"]),
            active(json!([])),
            limited,
        ]);
        let (end, _, page) = walk(&http, args.clone()).await;
        assert_eq!(end.stop_reason, StopReason::Error);
        let error = page.error.unwrap();
        assert_eq!(
            (error.class, error.retry_after_s),
            (GetErrorClass::RateLimited, Some(45))
        );

        let source = Source {
            http: &login,
            token: None,
        };
        let page = source.principals(args.as_object().unwrap()).await.unwrap();
        assert_eq!(page.stop_reason, StopReason::Auth);
        assert!(source.list(&Map::new()).await.is_err(), "no guild_id");
        assert!(source.principals(&Map::new()).await.is_err());
    }

    #[tokio::test]
    async fn gone_needs_a_server_that_answered_without_the_item() {
        let thread_key = format!("discord:{G}:thread:{T}");
        let keys = [thread_key.as_str(), DAY_300];
        let info = |id: &str, status: u16, body: Value| {
            ex(&format!("/channels/{id}"), json!({}), status, body)
        };
        let thread = || {
            let body = json!({"id": T, "type": 11, "name": "t", "parent_id": "300"});
            info(T, 200, body)
        };
        let day = |body: Value| {
            let after = item_v2::snowflake_at(1_764_633_600) - 1;
            let query = json!({"limit": "100", "after": after.to_string()});
            ex("/channels/300/messages", query, 200, body)
        };
        let no_root = || {
            let unknown = json!({"message": "Unknown Message", "code": 10008});
            ex(
                &format!("/channels/300/messages/{T}"),
                json!({}),
                404,
                unknown,
            )
        };
        let empty = |history: u16| {
            vec![
                roles(),
                info("300", 200, channel("300")),
                thread(),
                messages(T, json!([])),
                no_root(),
                day(json!([])),
                archive("300", PUBLIC, history),
            ]
        };
        let blank = vec![
            roles(),
            info("300", 200, channel("300")),
            thread(),
            messages(T, message("")),
            no_root(),
            day(message("")),
            application(0),
        ];
        let mut no_server = roles();
        no_server.status = 404;
        no_server.body = json!({"message": "Unknown Guild", "code": 10004});
        // A 404 that is not Discord's own word: anything on the way may have answered it.
        let bare = json!({"message": "404: Not Found", "code": 0});
        let bare = vec![roles(), info(T, 404, bare), info("300", 404, json!({}))];
        // A channel of a kind this source does not read, or an answer that is no channel.
        let stage = json!({"id": "300", "type": 13, "name": "stage"});
        let other_kind = vec![roles(), thread(), info("300", 200, stage)];
        let no_channel = vec![roles(), thread(), info("300", 200, json!({}))];
        // A success that holds no list is not an empty list.
        let no_list = vec![
            roles(),
            thread(),
            info("300", 200, channel("300")),
            messages(T, json!({})),
            day(json!({})),
        ];
        // The bot left the server, may not read history, or gets every text blank.
        for exchanges in [
            vec![no_server],
            empty(403),
            blank,
            bare,
            other_kind,
            no_channel,
            no_list,
        ] {
            let batch = get(&http(exchanges), &keys).await;
            assert_eq!(
                (batch.gone.len(), batch.failed.len()),
                (0, 2),
                "{:?}",
                batch.failed
            );
            assert!(batch.failed.values().all(|e| !is_gone(e)));
        }
        // The server answered, the history is readable, and nothing is left.
        assert_eq!(get(&http(empty(200)), &keys).await.gone, keys);
        let unknown = json!({"message": "Unknown Channel", "code": 10003});
        let deleted = http(vec![
            roles(),
            info(T, 404, unknown.clone()),
            info("300", 404, unknown),
        ]);
        assert_eq!(get(&deleted, &keys).await.gone, keys);
    }

    #[tokio::test]
    async fn a_day_whose_read_stops_early_is_not_gone() {
        // Every page the read may take holds only joins.
        let first = item_v2::snowflake_at(1_764_633_600);
        let info = ex("/channels/300", json!({}), 200, channel("300"));
        let mut all = vec![roles(), info, archive("300", PUBLIC, 200)];
        for page in 0..MAX_PAGES as u64 {
            let start = first + page * PAGE as u64;
            let joins: Vec<Value> = (start..start + PAGE as u64)
                .map(|id| json!({"id": id.to_string(), "type": 7, "content": ""}))
                .collect();
            let query = json!({"limit": "100", "after": (start - 1).to_string()});
            let joins = Value::Array(joins);
            all.push(ex("/channels/300/messages", query, 200, joins));
        }
        let batch = get(&http(all), &[DAY_300]).await;
        assert!(batch.gone.is_empty());
        assert_eq!(code(&batch.failed[DAY_300]), Some("read_cut_short"));
    }

    #[tokio::test]
    async fn an_answer_without_its_list_never_ends_a_listing_complete() {
        let named = json!({"guild_id": G, "channels": ["300"]});
        let broken = |at: usize| {
            let mut all = vec![roles(), channels(&["300"]), active(json!([]))];
            all.extend(whole("300"));
            // Past the roles, which hold permissions, not items.
            all[at].body = json!({});
            http(all)
        };
        for at in 1..6 {
            let http = broken(at);
            let (end, _, page) = walk(&http, named.clone()).await;
            // The private archive (4) is also read before the walk, to see if it may be full.
            assert_eq!((end.stop_reason, end.complete), (StopReason::Error, false));
            let error = page.error.unwrap();
            assert_eq!(code(&error), Some("malformed_answer"), "{at}");
            assert_eq!(error.class, GetErrorClass::Transient);
        }
    }

    #[test]
    fn cursors_round_trip_and_days_cut_at_midnight() {
        let cursor = Cursor {
            started: 5.0,
            guild: "1".into(),
            from: "0".into(),
            delta: false,
            full: false,
            parts: 0,
            unread: Unread::default(),
            content: None,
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
