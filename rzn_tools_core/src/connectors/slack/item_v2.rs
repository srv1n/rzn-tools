//! Slack in `rzn.item/v2`, conversation shape (connector-kit spec 2): pure mapping only.
//!
//! - A channel is the container (`published_in`) and decides who reads (`acl: container`).
//! - A thread (a message with replies) is one item, tree case: the root is a `post`, every reply
//!   a `comment` whose parent is the root (Slack threads are one level deep).
//! - Channel messages outside threads are one item per channel per UTC day, flat case: `message`
//!   blocks with no parent. The conversation step windows them.
//!
//! Keys: `slack:<team>:<channel>:thread:<root ts>` and `slack:<team>:<channel>:day:<YYYY-MM-DD>`.

use crate::item::{
    shared_item_fields, Acl, AclScope, Attachment, AuthHint, AuthKind, Block, ChangeType,
    DeltaHint, Description, FieldDescription, FieldType, Item, KindDescription, Listing, Party,
    Principal, PrincipalKind, RateHint, Shape, DAY_S,
};
use chrono::{DateTime, TimeZone, Utc};
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::sync::OnceLock;

pub(super) const THREAD: &str = "thread";
pub(super) const DAY: &str = "channel_day";
/// Bot scopes the source needs (public and private channels, members, emails).
pub(crate) const SCOPES: [&str; 6] = [
    "channels:history",
    "groups:history",
    "channels:read",
    "groups:read",
    "users:read",
    "users:read.email",
];
/// Tier 3 (`conversations.history`, `conversations.replies`): 50+ per minute per workspace
/// (https://docs.slack.dev/apis/web-api/rate-limits). Commercially distributed apps outside the
/// Marketplace are held to 1 per minute and 15 messages per page on those two methods
/// (https://docs.slack.dev/changelog/2025/05/29/rate-limit-changes-for-non-marketplace-apps); a
/// 429's `Retry-After` paces those, the hint stays the published tier.
pub(super) const RATE: RateHint = RateHint {
    requests_per_minute: 50,
    concurrency: 1,
};

/// What the mapping needs to know about a channel.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Channel {
    pub id: String,
    pub name: String,
    /// `None` when the source did not say: its readers are then unreadable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub private: Option<bool>,
}

impl Channel {
    pub fn from_slack(value: &Value) -> Option<Self> {
        let id = value.get("id")?.as_str()?.to_string();
        let name = value
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or(&id)
            .to_string();
        let flag = |name: &str| value.get(name).and_then(Value::as_bool);
        let private = match (flag("is_private"), flag("is_im"), flag("is_mpim")) {
            (_, Some(true), _) | (_, _, Some(true)) => Some(true),
            (Some(private), _, _) => Some(private),
            _ => None,
        };
        Some(Self { id, name, private })
    }
}

fn mention_pattern() -> &'static Regex {
    static PATTERN: OnceLock<Regex> = OnceLock::new();
    PATTERN.get_or_init(|| Regex::new(r"<@([UW][A-Z0-9]+)(\|[^>]*)?>").expect("mention pattern"))
}

fn link_pattern() -> &'static Regex {
    static PATTERN: OnceLock<Regex> = OnceLock::new();
    PATTERN.get_or_init(|| Regex::new(r"<([^@#!>|][^>|]*)(\|([^>]*))?>").expect("link pattern"))
}

/// Slack mrkdwn to plain text: `<@U1>` to `@U1`, `<url|label>` to `label (url)`, `<#C1|name>`
/// to `#name`, and the three escaped characters back.
pub(super) fn plain_text(text: &str) -> String {
    let text = mention_pattern().replace_all(text, "@$1");
    let text = Regex::new(r"<#[A-Z0-9]+\|([^>]*)>")
        .map(|re| re.replace_all(&text, "#$1").into_owned())
        .unwrap_or_else(|_| text.into_owned());
    let text = link_pattern().replace_all(&text, |caps: &regex::Captures<'_>| match caps.get(3) {
        Some(label) if !label.as_str().is_empty() => format!("{} ({})", label.as_str(), &caps[1]),
        _ => caps[1].to_string(),
    });
    text.replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&amp;", "&")
}

fn mentions(text: &str) -> Vec<String> {
    let mut ids: Vec<String> = mention_pattern()
        .captures_iter(text)
        .map(|caps| caps[1].to_string())
        .collect();
    ids.dedup();
    ids
}

/// A Slack `ts` (`1700000000.000100`) as RFC 3339 with microseconds.
pub(super) fn ts_date(ts: &str) -> Option<String> {
    let (secs, micros) = ts.split_once('.').unwrap_or((ts, "0"));
    let secs: i64 = secs.parse().ok()?;
    let micros: u32 = format!("{micros:0<6}")[..6].parse().ok()?;
    Utc.timestamp_opt(secs, micros * 1000)
        .single()
        .map(|dt| dt.to_rfc3339_opts(chrono::SecondsFormat::Micros, true))
}

/// The UTC day of a `ts`.
pub(super) fn ts_day(ts: &str) -> Option<String> {
    let date = ts_date(ts)?;
    DateTime::parse_from_rfc3339(&date)
        .ok()
        .map(|dt| dt.format("%Y-%m-%d").to_string())
}

fn text_of(message: &Value, key: &str) -> Option<String> {
    message
        .get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
}

pub(super) fn ts(message: &Value) -> Option<String> {
    text_of(message, "ts")
}

fn subtype(message: &Value) -> Option<String> {
    text_of(message, "subtype")
}

/// Messages that are conversation: plain, bot, file shares and `/me`; joins, topic changes
/// and the like are not.
pub(super) fn is_conversation(message: &Value) -> bool {
    matches!(
        subtype(message).as_deref(),
        None | Some("bot_message")
            | Some("file_share")
            | Some("me_message")
            | Some("thread_broadcast")
    )
}

/// A message that roots a thread with replies (a deleted root that keeps its replies included).
pub(super) fn is_thread_root(message: &Value) -> bool {
    let replies = message
        .get("reply_count")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    replies > 0 && text_of(message, "thread_ts") == ts(message)
}

pub(super) fn is_tombstone(message: &Value) -> bool {
    subtype(message).as_deref() == Some("tombstone")
}

/// A thread reply sent to the channel too: it belongs to its thread, not to the day.
pub(super) fn is_broadcast(message: &Value) -> bool {
    subtype(message).as_deref() == Some("thread_broadcast")
}

/// The `ts` a `message_deleted` event names.
pub(super) fn deleted_ts(message: &Value) -> Option<String> {
    (subtype(message).as_deref() == Some("message_deleted"))
        .then(|| text_of(message, "deleted_ts"))
        .flatten()
}

pub(super) fn thread_key(team: &str, channel: &str, root_ts: &str) -> String {
    format!("slack:{team}:{channel}:thread:{root_ts}")
}

pub(super) fn day_key(team: &str, channel: &str, day: &str) -> String {
    format!("slack:{team}:{channel}:day:{day}")
}

/// A key's parts: team, channel, kind (`thread` or `day`) and the root `ts` or the day.
pub(super) fn parse_key(key: &str) -> Option<(&str, &str, &str, &str)> {
    let mut parts = key.splitn(5, ':');
    if parts.next()? != "slack" {
        return None;
    }
    let (team, channel, kind, rest) = (parts.next()?, parts.next()?, parts.next()?, parts.next()?);
    matches!(kind, "thread" | "day").then_some((team, channel, kind, rest))
}

fn channel_url(team: &str, channel: &str) -> String {
    format!("https://app.slack.com/client/{team}/{channel}")
}

fn thread_url(team: &str, channel: &str, root_ts: &str) -> String {
    format!("https://app.slack.com/client/{team}/{channel}/thread/{channel}-{root_ts}")
}

fn place(team: &str, channel: &Channel) -> Party {
    Party::named(format!("#{}", channel.name))
        .with_id(channel.id.clone())
        .with_url(channel_url(team, &channel.id))
}

/// Who reads a channel's items (spec 4.3): a public channel is the workspace's members; a
/// private channel, DM or group DM is its own synced group, whose members the `principals` tool
/// lists. A channel whose visibility is unknown is unreadable, so it narrows to the owner.
pub(super) fn channel_acl(team: &str, channel: &Channel) -> Acl {
    let principal = match channel.private {
        Some(false) => Principal {
            kind: PrincipalKind::EveryoneInternal,
            id: team.to_string(),
            directory: team.to_string(),
            email: None,
            display: Some("workspace members".into()),
        },
        Some(true) => Principal {
            kind: PrincipalKind::Group,
            id: channel.id.clone(),
            directory: team.to_string(),
            email: None,
            display: Some(format!("#{}", channel.name)),
        },
        None => return Acl::unreadable("the channel's visibility is unknown"),
    };
    Acl {
        inherited_from: Some(channel.id.clone()),
        ..Acl::of(vec![principal])
    }
}

fn author(message: &Value) -> Party {
    let profile = message.get("user_profile");
    let id = text_of(message, "user").or_else(|| text_of(message, "bot_id"));
    let name = profile
        .and_then(|p| text_of(p, "display_name").or_else(|| text_of(p, "real_name")))
        .or_else(|| text_of(message, "username"))
        .or_else(|| id.clone())
        .unwrap_or_else(|| "unknown".into());
    match id {
        Some(id) => Party::named(name).with_id(id),
        None => Party::named(name),
    }
}

fn edited_ts(message: &Value) -> Option<String> {
    message.get("edited").and_then(|e| text_of(e, "ts"))
}

fn block(message: &Value, kind: &str) -> Option<Block> {
    let ts = ts(message)?;
    let raw = message.get("text").and_then(Value::as_str).unwrap_or("");
    let mut block = Block::new(ts.clone(), kind, plain_text(raw));
    block.author = Some(author(message));
    block.published_at = ts_date(&ts);
    block.fields = crate::item::fields(json!({
        "mentions": mentions(raw),
        "edited_at": edited_ts(message).and_then(|e| ts_date(&e)),
    }));
    block.attachments = message
        .get("files")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .map(|file| Attachment {
            kind: "document".into(),
            id: text_of(file, "id"),
            title: text_of(file, "name").or_else(|| text_of(file, "title")),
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

fn title_from(text: &str) -> String {
    let line = text
        .lines()
        .find(|l| !l.trim().is_empty())
        .unwrap_or("")
        .trim();
    let mut title: String = line.chars().take(80).collect();
    if line.chars().count() > 80 {
        title.push('…');
    }
    title
}

/// A thread listing entry, from its root message as `conversations.history` lists it. The
/// marker moves with a new reply, an edit of the root or a deleted root.
pub(super) fn thread_entry(team: &str, channel: &Channel, root: &Value) -> Option<Item> {
    let root_ts = ts(root)?;
    let marker = format!(
        "r={};l={};e={};t={}",
        root.get("reply_count").and_then(Value::as_u64).unwrap_or(0),
        text_of(root, "latest_reply").unwrap_or_default(),
        edited_ts(root).unwrap_or_default(),
        u8::from(is_tombstone(root)),
    );
    let text = plain_text(root.get("text").and_then(Value::as_str).unwrap_or(""));
    Some(
        Item::new(
            thread_key(team, &channel.id, &root_ts),
            THREAD,
            thread_url(team, &channel.id, &root_ts),
        )
        .with_title(title_from(&text))
        .with_published_at(ts_date(&root_ts))
        .with_published_in(place(team, channel))
        .with_marker(Some(marker))
        .with_acl(channel_acl(team, channel)),
    )
}

/// A day listing entry: its marker counts the day's messages and names the latest change.
pub(super) fn day_entry(team: &str, channel: &Channel, day: &str, count: u64, last: &str) -> Item {
    Item::new(
        day_key(team, &channel.id, day),
        DAY,
        channel_url(team, &channel.id),
    )
    .with_title(format!("#{} {day}", channel.name))
    .with_published_at(Some(format!("{day}T00:00:00Z")))
    .with_published_in(place(team, channel))
    .with_marker(Some(format!("n={count};e={last}")))
    .with_acl(channel_acl(team, channel))
}

/// The latest change a message makes: its edit, else its own `ts`.
pub(super) fn change_ts(message: &Value) -> String {
    edited_ts(message)
        .or_else(|| ts(message))
        .unwrap_or_default()
}

/// A whole thread from `conversations.replies` (root first). A deleted root leaves its replies
/// as a thread without a root post, so they carry no parent. `None` when nothing is left.
pub(super) fn thread_item(team: &str, channel: &Channel, messages: &[Value]) -> Option<Item> {
    let root = messages.first()?;
    let root_ts = ts(root)?;
    let root_kept = !is_tombstone(root) && is_conversation(root);
    let mut blocks = Vec::with_capacity(messages.len());
    if root_kept {
        blocks.push(block(root, "post")?);
    }
    for reply in &messages[1..] {
        if !is_conversation(reply) || is_tombstone(reply) {
            continue;
        }
        if let Some(mut reply) = block(reply, "comment") {
            if root_kept {
                reply.parent = Some(root_ts.clone());
            }
            blocks.push(reply);
        }
    }
    if blocks.is_empty() {
        return None;
    }
    let title = title_from(&blocks[0].text);
    let entry = thread_entry(team, channel, root)?;
    let item = Item::new(entry.key, THREAD, entry.url)
        .with_title(title)
        .with_published_in(place(team, channel))
        .with_marker(entry.marker)
        .with_acl(channel_acl(team, channel));
    Some(head_from_blocks(item, blocks))
}

/// A whole day of a channel from `conversations.history` over the day: the messages outside
/// threads, oldest first. `None` when there are none (the day is gone).
pub(super) fn day_item(
    team: &str,
    channel: &Channel,
    day: &str,
    messages: &[Value],
) -> Option<Item> {
    let mut kept: Vec<&Value> = messages
        .iter()
        .filter(|m| day_message(m) && ts(m).and_then(|t| ts_day(&t)).as_deref() == Some(day))
        .collect();
    kept.sort_by(|a, b| ts_order(&ts(a).unwrap_or_default(), &ts(b).unwrap_or_default()));
    let blocks: Vec<Block> = kept.iter().filter_map(|m| block(m, "message")).collect();
    if blocks.is_empty() {
        return None;
    }
    let count = blocks.len() as u64;
    let last = kept
        .iter()
        .map(|m| change_ts(m))
        .max_by(|a, b| ts_order(a, b))
        .unwrap_or_default();
    let entry = day_entry(team, channel, day, count, &last);
    let item = Item::new(entry.key, DAY, entry.url)
        .with_title(entry.title.unwrap_or_default())
        .with_published_in(place(team, channel))
        .with_marker(entry.marker)
        .with_acl(channel_acl(team, channel));
    Some(head_from_blocks(item, blocks))
}

/// A message that belongs to its day: conversation outside any thread.
pub(super) fn day_message(message: &Value) -> bool {
    is_conversation(message)
        && !is_broadcast(message)
        && !is_thread_root(message)
        && !is_tombstone(message)
        && text_of(message, "thread_ts").map_or(true, |t| Some(t) == ts(message))
}

/// Orders two `ts` values numerically.
pub(super) fn ts_order(a: &str, b: &str) -> std::cmp::Ordering {
    let parse = |t: &str| -> (u64, u64) {
        let (s, f) = t.split_once('.').unwrap_or((t, "0"));
        (
            s.parse().unwrap_or(0),
            format!("{f:0<6}").parse().unwrap_or(0),
        )
    };
    parse(a).cmp(&parse(b))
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
        scopes: vec!["channels".into(), "types".into()],
        list_tool: "list".into(),
        get_tool: "get".into(),
        fields,
        shape: Some(Shape::Conversation),
        auth: Some(AuthHint {
            kind: AuthKind::Oauth,
            provider: Some("slack".into()),
            scopes: SCOPES.iter().map(|s| s.to_string()).collect(),
        }),
        // A delta looks 7 days back. A reply to an older thread, an emptied day and the older
        // history of a channel the app just joined show only in a full listing: a call per 200
        // messages at 50 a minute, so a million messages take 100 minutes of the quota.
        delta: Some(DeltaHint {
            deletes: true,
            full_list_interval_s: Some(7 * DAY_S),
        }),
        recheck_interval_s: Some(recheck_interval_s),
        rate: Some(RATE),
        acl: Some(AclScope::Container),
    }
}

pub(super) fn description() -> Description {
    Description::new(
        "slack",
        vec![
            // The marker shows replies and an edited root, not an edited reply. A re-read is a
            // call per thread at 50 a minute: 10,000 threads take 3.3 hours of the quota.
            kind(THREAD, "slack:<team>:<channel>:thread:<root ts>", 7 * DAY_S),
            // The marker counts the day's messages and names the latest edit, so it shows every
            // change of text; a removed file or a renamed author is what is left.
            kind(DAY, "slack:<team>:<channel>:day:<YYYY-MM-DD>", 30 * DAY_S),
        ],
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn channel(private: Option<bool>) -> Channel {
        Channel {
            id: "C1".into(),
            name: "general".into(),
            private,
        }
    }

    #[test]
    fn text_mentions_links_and_dates() {
        assert_eq!(
            plain_text("hi <@U1> see <https://a.example.com|docs> in <#C9|eng> &amp; <https://b.example.com>"),
            "hi @U1 see docs (https://a.example.com) in #eng & https://b.example.com"
        );
        assert_eq!(mentions("<@U1> and <@W2|x>"), vec!["U1", "W2"]);
        assert_eq!(
            ts_date("1700000000.000100").as_deref(),
            Some("2023-11-14T22:13:20.000100Z")
        );
        assert_eq!(ts_day("1700000000.000100").as_deref(), Some("2023-11-14"));
        assert_eq!(
            parse_key("slack:T1:C1:thread:1700000000.000100"),
            Some(("T1", "C1", "thread", "1700000000.000100"))
        );
        assert!(parse_key("slack:T1:C1:file:x").is_none());
    }

    #[test]
    fn a_thread_is_a_tree_whose_replies_answer_the_root() {
        let messages = vec![
            json!({"ts": "1700000000.000100", "thread_ts": "1700000000.000100", "reply_count": 2,
                   "user": "U1", "text": "Deploy plan?"}),
            json!({"ts": "1700000060.000200", "thread_ts": "1700000000.000100", "user": "U2", "text": "Friday"}),
            json!({"ts": "1700000120.000300", "thread_ts": "1700000000.000100", "user": "U1", "text": "ok <@U2>"}),
        ];
        let item = thread_item("T1", &channel(Some(false)), &messages).unwrap();
        item.check().unwrap();
        assert_eq!(item.blocks[0].kind, "post");
        assert!(item.blocks[1..]
            .iter()
            .all(|b| b.parent.as_deref() == Some("1700000000.000100")));
        assert_eq!(item.blocks[2].author, None, "same author as the item");
        assert_eq!(
            item.blocks[1].author.as_ref().unwrap().id.as_deref(),
            Some("U2")
        );
        assert_eq!(item.blocks[2].fields["mentions"], json!(["U2"]));
        assert_eq!(
            item.acl.as_ref().unwrap().principals[0].kind,
            PrincipalKind::EveryoneInternal
        );
    }

    #[test]
    fn a_deleted_root_leaves_its_replies_without_a_parent() {
        let messages = vec![
            json!({"ts": "1.000100", "thread_ts": "1.000100", "reply_count": 1, "subtype": "tombstone", "text": "This message was deleted."}),
            json!({"ts": "2.000100", "thread_ts": "1.000100", "user": "U2", "text": "still here"}),
        ];
        let item = thread_item("T1", &channel(Some(true)), &messages).unwrap();
        item.check().unwrap();
        assert_eq!(
            (item.blocks.len(), item.blocks[0].parent.as_ref()),
            (1, None)
        );
    }

    #[test]
    fn a_day_keeps_only_unthreaded_conversation() {
        let messages = vec![
            json!({"ts": "1700000300.000000", "user": "U1", "text": "late"}),
            json!({"ts": "1700000200.000000", "user": "U1", "subtype": "channel_join", "text": "joined"}),
            json!({"ts": "1700000100.000000", "thread_ts": "1700000100.000000", "reply_count": 3, "user": "U1", "text": "root"}),
            json!({"ts": "1700000050.000000", "thread_ts": "1700000100.000000", "subtype": "thread_broadcast", "user": "U2", "text": "b"}),
            json!({"ts": "1700000000.000000", "user": "U2", "text": "early", "edited": {"ts": "1700000400.000000"}}),
        ];
        let item = day_item("T1", &channel(Some(false)), "2023-11-14", &messages).unwrap();
        item.check().unwrap();
        let texts: Vec<_> = item.blocks.iter().map(|b| b.text.as_str()).collect();
        assert_eq!(texts, ["early", "late"]);
        assert_eq!(item.marker.as_deref(), Some("n=2;e=1700000400.000000"));
        assert!(day_item("T1", &channel(Some(false)), "2023-11-15", &messages).is_none());
    }

    #[test]
    fn permissions_follow_the_channel_and_unknown_is_unreadable() {
        let private = channel_acl("T1", &channel(Some(true)));
        assert_eq!(private.principals[0].kind, PrincipalKind::Group);
        assert_eq!(private.principals[0].id, "C1");
        assert!(channel_acl("T1", &channel(None)).unreadable.is_some());
        let im = Channel::from_slack(&json!({"id": "D1", "is_im": true})).unwrap();
        assert_eq!(im.private, Some(true));
        let unknown = Channel::from_slack(&json!({"id": "C2", "name": "x"})).unwrap();
        assert_eq!(unknown.private, None);
    }
}
