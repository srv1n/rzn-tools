//! Discord in `rzn.item/v2`, conversation shape (connector-kit spec 2): pure mapping only.
//!
//! - A guild channel is the container (`published_in`) and decides who reads (`acl: container`).
//! - A thread (a thread channel, or a forum post) is one item, tree case: the starter message is
//!   the `post` root, every other message a `comment` whose parent is the message it replies to
//!   (`message_reference.message_id`) when that is in the thread, else the root.
//! - Messages in a channel outside threads are one item per channel per UTC day, flat case:
//!   `message` blocks, a reply's `parent` set only when the replied message is earlier in the same
//!   day. The conversation step windows them.
//!
//! Keys: `discord:<guild>:thread:<thread id>` and `discord:<guild>:<channel>:day:<YYYY-MM-DD>`.
//!
//! Sources: https://docs.discord.com/developers/resources/message (message and reference
//! fields), .../resources/channel (types, `permission_overwrites`, thread ids),
//! .../topics/permissions (bits and overwrite order), .../topics/rate-limits.

use crate::item::{
    shared_item_fields, Acl, AclScope, Attachment, AuthHint, AuthKind, Block, ChangeType,
    DeltaHint, Description, FieldDescription, FieldType, Item, KindDescription, Listing, Party,
    Principal, PrincipalKind, RateHint, Shape, DAY_S,
};
use chrono::{DateTime, TimeZone, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::BTreeMap;

pub(super) const THREAD: &str = "thread";
pub(super) const DAY: &str = "channel_day";
/// What the bot needs: the View Channels and Read Message History permissions, and two
/// privileged intents (the message content REST returns, and the member list `principals` reads).
pub(crate) const SCOPES: [&str; 4] = [
    "VIEW_CHANNEL",
    "READ_MESSAGE_HISTORY",
    "intent:MESSAGE_CONTENT",
    "intent:GUILD_MEMBERS",
];
/// "All bots can make up to 50 requests per second" (https://docs.discord.com/developers/topics/rate-limits);
/// the per-route limits are not published, only sent as headers and as a 429's `Retry-After`. The
/// hint stays at 5 per second, far inside the global limit, and a 429 paces the rest.
pub(super) const RATE: RateHint = RateHint {
    requests_per_minute: 300,
    concurrency: 1,
};

/// Channel types that carry messages (`GUILD_TEXT`, `GUILD_ANNOUNCEMENT`) or threads
/// (`GUILD_FORUM`, `GUILD_MEDIA`).
pub(super) const TEXT: u8 = 0;
pub(super) const ANNOUNCEMENT: u8 = 5;
const FORUM: u8 = 15;
const MEDIA: u8 = 16;
const PUBLIC_THREAD: u8 = 11;
const ANNOUNCEMENT_THREAD: u8 = 10;
const PRIVATE_THREAD: u8 = 12;

const VIEW_CHANNEL: u64 = 1 << 10;
const READ_MESSAGE_HISTORY: u64 = 1 << 16;
const READ: u64 = VIEW_CHANNEL | READ_MESSAGE_HISTORY;

/// The guild facts that permissions need: the `@everyone` role (its id is the guild's) and the
/// role names.
#[derive(Debug, Clone, Default)]
pub(super) struct Guild {
    pub id: String,
    /// `None` when the roles list did not hold the `@everyone` role: every channel is unreadable.
    pub everyone: Option<u64>,
    pub roles: BTreeMap<String, String>,
}

impl Guild {
    pub fn from_roles(id: &str, roles: &Value) -> Self {
        let mut guild = Guild {
            id: id.to_string(),
            ..Guild::default()
        };
        for role in roles.as_array().into_iter().flatten() {
            let Some(role_id) = text_of(role, "id") else {
                continue;
            };
            if role_id == id {
                guild.everyone = permission_bits(role.get("permissions"));
            }
            let name = text_of(role, "name").unwrap_or_else(|| role_id.clone());
            guild.roles.insert(role_id, name);
        }
        guild
    }
}

/// What the mapping needs to know about a channel.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Channel {
    pub id: String,
    pub name: String,
    pub kind: u8,
    pub acl: Acl,
}

impl Channel {
    /// `None` for a channel that is not a source (voice, category, thread, ...).
    pub fn from_discord(value: &Value, guild: &Guild) -> Option<Self> {
        let kind = u8::try_from(value.get("type")?.as_u64()?).ok()?;
        if !matches!(kind, TEXT | ANNOUNCEMENT | FORUM | MEDIA) {
            return None;
        }
        let id = text_of(value, "id")?;
        let name = text_of(value, "name").unwrap_or_else(|| id.clone());
        Some(Self {
            acl: channel_acl(guild, value),
            id,
            name,
            kind,
        })
    }

    /// Whether the channel can hold private threads: text channels only.
    pub fn has_private_threads(&self) -> bool {
        self.kind == TEXT
    }

    /// Whether the channel has a message history (a forum has only threads).
    pub fn has_history(&self) -> bool {
        matches!(self.kind, TEXT | ANNOUNCEMENT)
    }
}

/// A permission bit set; Discord sends it as a decimal string.
fn permission_bits(value: Option<&Value>) -> Option<u64> {
    match value? {
        Value::String(text) => text.trim().parse().ok(),
        Value::Number(number) => number.as_u64(),
        _ => None,
    }
}

struct Overwrite {
    id: String,
    member: bool,
    allow: u64,
    deny: u64,
}

fn overwrites(channel: &Value) -> Option<Vec<Overwrite>> {
    channel
        .get("permission_overwrites")?
        .as_array()?
        .iter()
        .map(|o| {
            Some(Overwrite {
                id: text_of(o, "id")?,
                member: o.get("type").and_then(Value::as_u64)? == 1,
                allow: permission_bits(o.get("allow"))?,
                deny: permission_bits(o.get("deny"))?,
            })
        })
        .collect()
}

/// Who reads a channel's items (spec 4.3), from its permission overwrites in the order Discord
/// computes them (https://docs.discord.com/developers/topics/permissions): `@everyone`'s base
/// permissions, less its channel denies, plus its channel allows.
///
/// - If `@everyone` can view and read history, the readers are the guild's members.
/// - Otherwise they are the roles and members an overwrite allows to view (and to read history,
///   by that overwrite or by `@everyone`). Administrators and the owner see everything but are
///   not listed: that narrows.
/// - Never widen: a deny of viewing or reading history on any role or member, a missing
///   overwrite list, an unknown `@everyone` role, or nobody allowed is unreadable.
pub(super) fn channel_acl(guild: &Guild, channel: &Value) -> Acl {
    let Some(base) = guild.everyone else {
        return Acl::unreadable("the @everyone role is unknown");
    };
    let Some(all) = overwrites(channel) else {
        return Acl::unreadable("the channel's permission overwrites are not readable");
    };
    let (allow, deny) = all
        .iter()
        .find(|o| !o.member && o.id == guild.id)
        .map_or((0, 0), |o| (o.allow, o.deny));
    let others: Vec<&Overwrite> = all
        .iter()
        .filter(|o| o.member || o.id != guild.id)
        .collect();
    if others.iter().any(|o| o.deny & READ != 0) {
        return Acl::unreadable("an overwrite denies viewing or history to a role or member");
    }
    let effective = (base & !deny) | allow;
    let mut principals = if effective & READ == READ {
        vec![Principal {
            kind: PrincipalKind::EveryoneInternal,
            id: guild.id.clone(),
            directory: guild.id.clone(),
            email: None,
            display: Some("guild members".into()),
        }]
    } else {
        let mut allowed: Vec<&Overwrite> = others
            .into_iter()
            .filter(|o| {
                o.allow & VIEW_CHANNEL != 0 && (o.allow | effective) & READ_MESSAGE_HISTORY != 0
            })
            .collect();
        allowed.sort_by(|a, b| (a.member, &a.id).cmp(&(b.member, &b.id)));
        allowed
            .into_iter()
            .map(|o| Principal {
                kind: if o.member {
                    PrincipalKind::User
                } else {
                    PrincipalKind::Group
                },
                id: o.id.clone(),
                directory: guild.id.clone(),
                email: None,
                display: (!o.member)
                    .then(|| guild.roles.get(&o.id).cloned())
                    .flatten(),
            })
            .collect()
    };
    if principals.is_empty() {
        return Acl::unreadable("no role or member is allowed to view the channel");
    }
    principals.dedup_by(|a, b| a.id == b.id);
    Acl {
        inherited_from: text_of(channel, "id"),
        ..Acl::of(principals)
    }
}

/// A thread's readers: its parent channel's, except a private thread (members only, and its
/// members need the privileged member intent per thread), which is unreadable.
pub(super) fn thread_acl(parent: &Channel, thread: &Value) -> Acl {
    match thread.get("type").and_then(Value::as_u64) {
        Some(t) if t == u64::from(PRIVATE_THREAD) => {
            Acl::unreadable("a private thread is readable by its members only")
        }
        Some(t) if t == u64::from(PUBLIC_THREAD) || t == u64::from(ANNOUNCEMENT_THREAD) => {
            parent.acl.clone()
        }
        _ => Acl::unreadable("the thread's type is unknown"),
    }
}

/// Whether a channel object is a thread the source lists, and not private.
pub(super) fn is_thread(value: &Value) -> bool {
    matches!(value.get("type").and_then(Value::as_u64), Some(10..=12))
}

pub(super) fn text_of(value: &Value, key: &str) -> Option<String> {
    match value.get(key)? {
        Value::String(s) => Some(s.trim().to_string()).filter(|s| !s.is_empty()),
        Value::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

const EPOCH_MS: i64 = 1_420_070_400_000;

/// A snowflake's creation time in Unix milliseconds.
pub(super) fn snowflake_ms(id: &str) -> Option<i64> {
    let id: u64 = id.parse().ok()?;
    i64::try_from(id >> 22).ok().map(|ms| ms + EPOCH_MS)
}

/// The smallest snowflake created at `unix_s`.
pub(super) fn snowflake_at(unix_s: i64) -> u64 {
    ((unix_s * 1000 - EPOCH_MS).max(0) as u64) << 22
}

fn rfc3339_ms(ms: i64) -> Option<DateTime<Utc>> {
    Utc.timestamp_millis_opt(ms).single()
}

/// The UTC day (`YYYY-MM-DD`) a snowflake was created on.
pub(super) fn snowflake_day(id: &str) -> Option<String> {
    rfc3339_ms(snowflake_ms(id)?).map(|dt| dt.format("%Y-%m-%d").to_string())
}

fn message_date(message: &Value) -> Option<String> {
    text_of(message, "timestamp")
        .and_then(|t| DateTime::parse_from_rfc3339(&t).ok())
        .map(|dt| {
            dt.with_timezone(&Utc)
                .to_rfc3339_opts(chrono::SecondsFormat::Micros, true)
        })
        .or_else(|| {
            let ms = snowflake_ms(&text_of(message, "id")?)?;
            rfc3339_ms(ms).map(|dt| dt.to_rfc3339_opts(chrono::SecondsFormat::Millis, true))
        })
}

pub(super) fn id(message: &Value) -> Option<String> {
    text_of(message, "id")
}

/// Orders two snowflakes numerically.
pub(super) fn id_order(a: &str, b: &str) -> std::cmp::Ordering {
    let parse = |t: &str| t.parse::<u64>().unwrap_or(0);
    parse(a).cmp(&parse(b))
}

/// Messages that are conversation: a default message or a reply, with text or an attachment.
/// Joins, pins, thread-created and starter-message notices are not.
pub(super) fn is_message(message: &Value) -> bool {
    let kind = message.get("type").and_then(Value::as_u64).unwrap_or(0);
    let has_text = text_of(message, "content").is_some();
    let has_files = message
        .get("attachments")
        .and_then(Value::as_array)
        .is_some_and(|a| !a.is_empty());
    matches!(kind, 0 | 19) && (has_text || has_files)
}

/// A default message or reply that shows nothing at all. An app without the Message Content
/// intent gets every message so (https://docs.discord.com/developers/resources/message): content,
/// embeds, attachments and components empty, poll left out.
pub(super) fn is_blank(message: &Value) -> bool {
    let kind = message.get("type").and_then(Value::as_u64).unwrap_or(0);
    let shown = |key: &str| match message.get(key) {
        None | Some(Value::Null) => false,
        Some(Value::Array(values)) => !values.is_empty(),
        Some(_) => true,
    };
    matches!(kind, 0 | 19)
        && text_of(message, "content").is_none()
        && ![
            "attachments",
            "embeds",
            "components",
            "sticker_items",
            "poll",
            "message_snapshots",
        ]
        .into_iter()
        .any(shown)
}

/// Whether an application (`GET /applications/@me`) may read message text: the
/// `GATEWAY_MESSAGE_CONTENT` flag, or its `_LIMITED` form for an app in under 100 servers
/// (https://docs.discord.com/developers/resources/application).
pub(super) fn reads_content(application: &Value) -> bool {
    let flags = application
        .get("flags")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    flags & (1 << 18 | 1 << 19) != 0
}

/// When a thread's archive status last changed, in Unix milliseconds.
pub(super) fn archive_change_ms(thread: &Value) -> Option<i64> {
    thread
        .pointer("/thread_metadata/archive_timestamp")
        .and_then(Value::as_str)
        .and_then(|t| DateTime::parse_from_rfc3339(t).ok())
        .map(|t| t.timestamp_millis())
}

/// A message that belongs to its day: conversation that is not the start of a thread.
pub(super) fn day_message(message: &Value) -> bool {
    is_message(message) && message.get("thread").map_or(true, Value::is_null)
}

/// The latest change a message makes, in Unix microseconds: its edit, else its creation.
pub(super) fn change_micros(message: &Value) -> i64 {
    let parse = |key: &str| {
        text_of(message, key)
            .and_then(|t| DateTime::parse_from_rfc3339(&t).ok())
            .map(|dt| dt.timestamp_micros())
    };
    parse("edited_timestamp")
        .or_else(|| parse("timestamp"))
        .or_else(|| {
            id(message)
                .and_then(|i| snowflake_ms(&i))
                .map(|ms| ms * 1000)
        })
        .unwrap_or(0)
}

pub(super) fn thread_key(guild: &str, thread: &str) -> String {
    format!("discord:{guild}:thread:{thread}")
}

pub(super) fn day_key(guild: &str, channel: &str, day: &str) -> String {
    format!("discord:{guild}:{channel}:day:{day}")
}

/// A parsed key.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Key<'a> {
    Thread {
        guild: &'a str,
        thread: &'a str,
    },
    Day {
        guild: &'a str,
        channel: &'a str,
        day: &'a str,
    },
}

pub(super) fn parse_key(key: &str) -> Option<Key<'_>> {
    let parts: Vec<&str> = key.split(':').collect();
    let numeric = |s: &str| !s.is_empty() && s.chars().all(|c| c.is_ascii_digit());
    match parts.as_slice() {
        ["discord", guild, "thread", thread] if numeric(guild) && numeric(thread) => {
            Some(Key::Thread { guild, thread })
        }
        ["discord", guild, channel, "day", day] if numeric(guild) && numeric(channel) => {
            Some(Key::Day {
                guild,
                channel,
                day,
            })
        }
        _ => None,
    }
}

fn channel_url(guild: &str, channel: &str) -> String {
    format!("https://discord.com/channels/{guild}/{channel}")
}

fn place(guild: &str, channel: &Channel) -> Party {
    Party::named(format!("#{}", channel.name))
        .with_id(channel.id.clone())
        .with_url(channel_url(guild, &channel.id))
}

fn author(message: &Value) -> Party {
    let user = message.get("author");
    let field = |name: &str| user.and_then(|u| text_of(u, name));
    let id = field("id");
    let name = field("global_name")
        .or_else(|| field("username"))
        .or_else(|| id.clone())
        .unwrap_or_else(|| "unknown".into());
    match id {
        Some(id) => Party::named(name).with_id(id),
        None => Party::named(name),
    }
}

/// Raw mentions to plain text: `<@id>` and `<@!id>` to `@name` from the message's `mentions`,
/// `<@&id>` to `@role`, `<#id>` to `#channel`.
pub(super) fn plain_text(message: &Value) -> String {
    let mut text = text_of(message, "content").unwrap_or_default();
    for user in message
        .get("mentions")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        let Some(id) = text_of(user, "id") else {
            continue;
        };
        let name = text_of(user, "global_name")
            .or_else(|| text_of(user, "username"))
            .unwrap_or_else(|| id.clone());
        text = text
            .replace(&format!("<@{id}>"), &format!("@{name}"))
            .replace(&format!("<@!{id}>"), &format!("@{name}"));
    }
    text
}

fn mentions(message: &Value) -> Vec<String> {
    let mut ids: Vec<String> = message
        .get("mentions")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|u| text_of(u, "id"))
        .collect();
    ids.dedup();
    ids
}

fn block(message: &Value, kind: &str) -> Option<Block> {
    let id = id(message)?;
    let mut block = Block::new(id, kind, plain_text(message));
    block.author = Some(author(message));
    block.published_at = message_date(message);
    block.fields = crate::item::fields(json!({
        "mentions": mentions(message),
        "edited_at": text_of(message, "edited_timestamp"),
    }));
    block.attachments = message
        .get("attachments")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .map(|file| Attachment {
            kind: "document".into(),
            id: text_of(file, "id"),
            title: text_of(file, "filename"),
            ..Attachment::default()
        })
        .collect();
    let reactions: u64 = message
        .get("reactions")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|r| r.get("count").and_then(Value::as_u64))
        .sum();
    if reactions > 0 {
        block.counts = crate::item::counts(json!({ "reactions": reactions }));
    }
    Some(block)
}

/// The message a reply answers (`message_reference.message_id`).
fn reference(message: &Value) -> Option<String> {
    message
        .get("message_reference")
        .and_then(|r| text_of(r, "message_id"))
}

/// Blocks keep their author and date only where they differ from the item's.
fn head_from_blocks(mut item: Item, blocks: Vec<Block>) -> Item {
    let first_author = blocks.first().and_then(|b| b.author.clone());
    let first_date = blocks.first().and_then(|b| b.published_at.clone());
    if let Some(author) = &first_author {
        item = item.with_author(author.clone());
    }
    item = item.with_published_at(first_date.clone());
    item.blocks = blocks
        .into_iter()
        .map(|mut block| {
            if block.author == first_author {
                block.author = None;
            }
            if block.published_at == first_date {
                block.published_at = None;
            }
            block
        })
        .collect();
    item
}

fn thread_url(guild: &str, thread: &str) -> String {
    channel_url(guild, thread)
}

/// A thread's listing marker: its message count (deleted messages leave it) and its last message.
fn thread_marker(thread: &Value) -> String {
    format!(
        "n={};l={}",
        thread
            .get("message_count")
            .and_then(Value::as_u64)
            .unwrap_or(0),
        text_of(thread, "last_message_id").unwrap_or_default()
    )
}

/// A thread listing entry from its channel object.
pub(super) fn thread_entry(guild: &str, parent: &Channel, thread: &Value) -> Option<Item> {
    let thread_id = text_of(thread, "id")?;
    let name = text_of(thread, "name").unwrap_or_else(|| thread_id.clone());
    Some(
        Item::new(
            thread_key(guild, &thread_id),
            THREAD,
            thread_url(guild, &thread_id),
        )
        .with_title(name)
        .with_published_at(
            snowflake_ms(&thread_id)
                .and_then(rfc3339_ms)
                .map(|dt| dt.to_rfc3339_opts(chrono::SecondsFormat::Millis, true)),
        )
        .with_published_in(place(guild, parent))
        .with_marker(Some(thread_marker(thread)))
        .with_acl(thread_acl(parent, thread)),
    )
}

/// A day listing entry: its marker counts the day's messages and names the latest change.
pub(super) fn day_entry(
    guild: &str,
    channel: &Channel,
    day: &str,
    count: u64,
    last_micros: i64,
) -> Item {
    Item::new(
        day_key(guild, &channel.id, day),
        DAY,
        channel_url(guild, &channel.id),
    )
    .with_title(format!("#{} {day}", channel.name))
    .with_published_at(Some(format!("{day}T00:00:00Z")))
    .with_published_in(place(guild, channel))
    .with_marker(Some(format!("n={count};e={last_micros}")))
    .with_acl(channel.acl.clone())
}

/// A whole thread: the starter message `root` (the thread's id is its message's id) first, then
/// the thread's messages oldest first. A reply's parent is the message it references when that is
/// earlier in the item, else the root. Without a root (its message deleted) only references
/// that resolve give a parent. `None` when nothing is left.
pub(super) fn thread_item(
    guild: &str,
    parent: &Channel,
    thread: &Value,
    root: Option<&Value>,
    messages: &[Value],
) -> Option<Item> {
    let thread_id = text_of(thread, "id")?;
    let root_id = root.and_then(id);
    let mut blocks: Vec<Block> = Vec::new();
    if let Some(root) = root.filter(|r| is_message(r)) {
        blocks.push(block(root, "post")?);
    }
    let has_root = !blocks.is_empty();
    for message in messages {
        if !is_message(message) || id(message) == root_id {
            continue;
        }
        let Some(mut reply) = block(message, if has_root { "comment" } else { "message" }) else {
            continue;
        };
        let referenced = reference(message).filter(|r| blocks.iter().any(|b| &b.id == r));
        reply.parent = referenced.or_else(|| has_root.then(|| blocks[0].id.clone()));
        blocks.push(reply);
    }
    if blocks.is_empty() {
        return None;
    }
    let item = Item::new(
        thread_key(guild, &thread_id),
        THREAD,
        thread_url(guild, &thread_id),
    )
    .with_title(text_of(thread, "name").unwrap_or_else(|| thread_id.clone()))
    .with_published_in(place(guild, parent))
    .with_marker(Some(thread_marker(thread)))
    .with_acl(thread_acl(parent, thread));
    Some(head_from_blocks(item, blocks))
}

/// A whole day of a channel: the messages outside threads, oldest first, a reply linked to the
/// message it answers when that is earlier the same day. `None` when there are none.
pub(super) fn day_item(
    guild: &str,
    channel: &Channel,
    day: &str,
    messages: &[Value],
) -> Option<Item> {
    let mut kept: Vec<&Value> = messages
        .iter()
        .filter(|m| day_message(m) && id(m).and_then(|i| snowflake_day(&i)).as_deref() == Some(day))
        .collect();
    kept.sort_by(|a, b| id_order(&id(a).unwrap_or_default(), &id(b).unwrap_or_default()));
    let mut blocks: Vec<Block> = Vec::with_capacity(kept.len());
    for message in &kept {
        let Some(mut block) = block(message, "message") else {
            continue;
        };
        block.parent = reference(message).filter(|r| blocks.iter().any(|b| &b.id == r));
        blocks.push(block);
    }
    if blocks.is_empty() {
        return None;
    }
    let last = kept.iter().map(|m| change_micros(m)).max().unwrap_or(0);
    let entry = day_entry(guild, channel, day, blocks.len() as u64, last);
    let item = Item::new(entry.key, DAY, entry.url)
        .with_title(entry.title.unwrap_or_default())
        .with_published_in(place(guild, channel))
        .with_marker(entry.marker)
        .with_acl(channel.acl.clone());
    Some(head_from_blocks(item, blocks))
}

fn kind(kind: &str, identity: &str, recheck_interval_s: u64) -> KindDescription {
    let mut fields = shared_item_fields();
    fields.extend([
        FieldDescription::passage("mentions", FieldType::String).list(),
        FieldDescription::passage("edited_at", FieldType::Date),
        FieldDescription::passage("reactions", FieldType::Number).count(),
    ]);
    KindDescription {
        kind: kind.to_string(),
        identity: identity.to_string(),
        listing: Listing::Full,
        change_types: ChangeType::all(),
        get_batch_max: super::source::GET_BATCH_MAX,
        scopes: vec!["guild_id".into(), "channels".into()],
        list_tool: "list".into(),
        get_tool: "get".into(),
        fields,
        shape: Some(Shape::Conversation),
        auth: Some(AuthHint {
            kind: AuthKind::Token,
            provider: Some("discord".into()),
            scopes: SCOPES.iter().map(|s| s.to_string()).collect(),
        }),
        // Discord reports no deletions: a deleted message changes its item's marker, and a
        // deleted thread or empty day answers `gone` or is absent from a full listing. That and
        // the older history of a channel the bot just gained are what a delta (7 days back)
        // misses. A call per 100 messages at 300 a minute: a million messages take 33 minutes.
        delta: Some(DeltaHint {
            deletes: false,
            full_list_interval_s: Some(7 * DAY_S),
        }),
        recheck_interval_s: Some(recheck_interval_s),
        rate: Some(RATE),
        acl: Some(AclScope::Container),
    }
}

pub(super) fn description() -> Description {
    Description::new(
        "discord",
        vec![
            // The marker is the message count and the last message id: no edit ever moves it, the
            // starter message's included, so the re-read is the only thing that finds one.
            kind(THREAD, "discord:<guild>:thread:<thread id>", DAY_S),
            // The marker counts the day's messages and names the latest edit, so it shows every
            // change of text; a removed attachment or a renamed author is what is left.
            kind(
                DAY,
                "discord:<guild>:<channel>:day:<YYYY-MM-DD>",
                30 * DAY_S,
            ),
        ],
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    const GUILD: &str = "100";

    fn guild(everyone: u64) -> Guild {
        Guild::from_roles(
            GUILD,
            &json!([
                {"id": GUILD, "name": "@everyone", "permissions": everyone.to_string()},
                {"id": "200", "name": "mods", "permissions": "0"},
            ]),
        )
    }

    fn channel(overwrites: Value) -> Value {
        json!({"id": "300", "type": 0, "name": "general", "permission_overwrites": overwrites})
    }

    fn ow(id: &str, kind: u8, allow: u64, deny: u64) -> Value {
        json!({"id": id, "type": kind, "allow": allow.to_string(), "deny": deny.to_string()})
    }

    #[test]
    fn permissions_follow_the_overwrites_and_never_widen() {
        let g = guild(READ);
        let public = channel_acl(&g, &channel(json!([])));
        assert_eq!(public.principals[0].kind, PrincipalKind::EveryoneInternal);
        assert_eq!(public.principals[0].id, GUILD);

        let hidden = channel(json!([
            ow(GUILD, 0, 0, VIEW_CHANNEL),
            ow("200", 0, VIEW_CHANNEL, 0),
            ow("7", 1, VIEW_CHANNEL, 0),
        ]));
        let restricted = channel_acl(&g, &hidden);
        let ids: Vec<_> = restricted
            .principals
            .iter()
            .map(|p| (p.kind, p.id.as_str()))
            .collect();
        assert_eq!(
            ids,
            [(PrincipalKind::Group, "200"), (PrincipalKind::User, "7")]
        );
        assert_eq!(restricted.principals[0].display.as_deref(), Some("mods"));

        let deny_one = channel(json!([ow("200", 0, 0, VIEW_CHANNEL)]));
        assert!(channel_acl(&g, &deny_one).unreadable.is_some());
        let nobody = channel(json!([ow(GUILD, 0, 0, VIEW_CHANNEL)]));
        assert!(channel_acl(&g, &nobody).unreadable.is_some());
        let no_list = json!({"id": "300", "type": 0});
        assert!(channel_acl(&g, &no_list).unreadable.is_some());
        let no_everyone = Guild::from_roles(GUILD, &json!([]));
        assert!(channel_acl(&no_everyone, &channel(json!([])))
            .unreadable
            .is_some());
        // @everyone without the base view bit but allowed by the channel reads as the guild.
        let base_less = guild(0);
        let allowed = channel(json!([ow(GUILD, 0, READ, 0)]));
        assert_eq!(
            channel_acl(&base_less, &allowed).principals[0].kind,
            PrincipalKind::EveryoneInternal
        );
    }

    #[test]
    fn snowflakes_give_days_and_cut_points() {
        // 2025-12-02T00:00:00Z
        let at = 1_764_633_600;
        let flake = snowflake_at(at);
        assert_eq!(
            snowflake_day(&flake.to_string()).as_deref(),
            Some("2025-12-02")
        );
        assert_eq!(
            snowflake_day(&(flake - 1).to_string()).as_deref(),
            Some("2025-12-01")
        );
        assert_eq!(
            parse_key("discord:1:thread:2"),
            Some(Key::Thread {
                guild: "1",
                thread: "2"
            })
        );
        assert_eq!(
            parse_key("discord:1:2:day:2025-12-02"),
            Some(Key::Day {
                guild: "1",
                channel: "2",
                day: "2025-12-02"
            })
        );
        assert!(parse_key("discord:1:2:file:x").is_none());
    }

    fn message(id: u64, user: &str, text: &str) -> Value {
        json!({"id": id.to_string(), "type": 0, "content": text,
               "timestamp": "2025-12-02T10:00:00.000000+00:00",
               "author": {"id": user, "username": format!("user{user}")}})
    }

    fn general() -> Channel {
        Channel::from_discord(&channel(json!([])), &guild(READ)).unwrap()
    }

    #[test]
    fn a_thread_is_a_tree_and_a_day_links_replies_it_can_resolve() {
        let flake = snowflake_at(1_764_680_000);
        let root = message(flake, "1", "Who owns the deploy?");
        let mut reply = message(flake + (1 << 22), "2", "me <@1>");
        reply["mentions"] = json!([{"id": "1", "username": "alice"}]);
        let mut nested = message(flake + (2 << 22), "1", "thanks");
        nested["type"] = json!(19);
        nested["message_reference"] = json!({"message_id": reply["id"], "channel_id": "300"});
        let thread = json!({"id": flake.to_string(), "type": 11, "name": "Deploy", "parent_id": "300",
                            "message_count": 2, "last_message_id": nested["id"]});
        let item = thread_item(
            GUILD,
            &general(),
            &thread,
            Some(&root),
            &[reply.clone(), nested.clone()],
        )
        .unwrap();
        item.check().unwrap();
        assert_eq!(item.blocks[0].kind, "post");
        assert_eq!(
            item.blocks[1].parent.as_deref(),
            Some(root["id"].as_str().unwrap())
        );
        assert_eq!(item.blocks[2].parent.as_deref(), reply["id"].as_str());
        assert_eq!(item.blocks[1].text, "me @alice");
        assert_eq!(item.blocks[1].fields["mentions"], json!(["1"]));
        let rootless = thread_item(GUILD, &general(), &thread, None, &[reply, nested]).unwrap();
        rootless.check().unwrap();
        assert_eq!(rootless.blocks[0].parent, None);
        assert_eq!(
            rootless.blocks[1].parent.as_deref(),
            Some(rootless.blocks[0].id.as_str())
        );

        let day = snowflake_day(&flake.to_string()).unwrap();
        let first = message(flake, "1", "question");
        let mut answer = message(flake + (5 << 22), "2", "answer");
        answer["message_reference"] = json!({"message_id": first["id"]});
        let mut stray = message(flake + (6 << 22), "2", "old reply");
        stray["message_reference"] = json!({"message_id": "9"});
        let mut started = message(flake + (7 << 22), "1", "has a thread");
        started["thread"] = json!({"id": started["id"]});
        let mut join = message(flake + (8 << 22), "1", "");
        join["type"] = json!(7);
        let item = day_item(
            GUILD,
            &general(),
            &day,
            &[join, started, stray, answer, first],
        )
        .unwrap();
        item.check().unwrap();
        let parents: Vec<_> = item.blocks.iter().map(|b| b.parent.is_some()).collect();
        assert_eq!(parents, [false, true, false], "{:?}", item.blocks);
        assert_eq!(
            item.blocks.len(),
            3,
            "joins and thread starters are not the day's"
        );
        assert!(day_item(GUILD, &general(), "2025-01-01", &[]).is_none());
    }
}
