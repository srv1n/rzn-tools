//! Hacker News in `rzn.item/v2`: one item per thread; the story text is the first block and every
//! comment is a block naming the comment it answers.

use super::types::{AlgoliaHit, HackerNewsItem, ItemType};
use super::{count_hn_comments, hn_created_at_hit, hn_created_at_item};
use super::{AlgoliaSearchResponse, HnFetchError};
use crate::item::{
    AclScope, AuthHint, AuthKind, Block, ChangeType, Description, FieldDescription, FieldType,
    GetError, GetErrorClass, Item, ItemsBatch, ItemsPage, KindDescription, Listing, Party, Shape,
    DAY_S,
};
use crate::utils::html_to_text;
use serde_json::json;

/// The identity of a thread: the story's id and nothing else, so a new reply, an edit or a score
/// change never changes it.
pub(super) fn thread_key(id: i64) -> String {
    format!("hackernews:item:{id}")
}

fn thread_url(id: i64) -> String {
    format!("https://news.ycombinator.com/item?id={id}")
}

fn hn_party() -> Party {
    Party::named("Hacker News")
        .with_id("news.ycombinator.com")
        .with_url("https://news.ycombinator.com")
}

fn user(name: &str) -> Party {
    Party::named(name)
        .with_id(name)
        .with_url(format!("https://news.ycombinator.com/user?id={name}"))
}

fn head(key: String, url: String, title: Option<&String>, author: Option<&String>) -> Item {
    let mut item = Item::new(key, "thread", url)
        .public()
        .with_title(title.cloned().unwrap_or_default())
        .with_published_in(hn_party());
    if let Some(name) = author.filter(|name| !name.is_empty()) {
        item = item.with_author(user(name));
    }
    item
}

/// A search hit: a story is a thread entry; a comment hit names its own id.
pub(super) fn hit_entry(hit: &AlgoliaHit) -> Option<Item> {
    let id = hit.object_id.as_ref().and_then(|s| s.parse::<i64>().ok())?;
    let (key, kind) = if hit.is_story() {
        (thread_key(id), "thread")
    } else {
        (format!("hackernews:comment:{id}"), "comment")
    };
    let mut item = head(
        key,
        thread_url(id),
        hit.title.as_ref().or(hit.story_title.as_ref()),
        hit.author.as_ref(),
    )
    .with_published_at(hn_created_at_hit(hit))
    .with_fields(json!({ "link": hit.url, "story_id": hit.story_id, "parent_id": hit.parent_id }))
    .with_counts(json!({ "points": hit.points }));
    item.kind = kind.to_string();
    if kind == "thread" {
        if let Some(n) = hit.num_comments.filter(|n| *n >= 0) {
            item = with_comment_hint(item, n as usize);
        }
    }
    Some(item)
}

/// The comment count as a cheap change hint: `marker` carries it and `counts.comments` shows it.
/// It is a hint only. An equal count does not prove the text is unchanged (a comment can be
/// edited, one deleted and one added keeps the count), so the reader still re-reads on a schedule.
fn with_comment_hint(item: Item, comments: usize) -> Item {
    let counts = json!({ "comments": comments });
    item.with_marker(Some(format!("comments:{comments}")))
        .with_counts(counts)
}

/// A front-page story as a listing entry. The comment count is known only when the story came
/// with its comment tree.
pub(super) fn story_entry(id: i64, story: &HackerNewsItem) -> Item {
    let entry = head(
        thread_key(id),
        thread_url(id),
        story.title.as_ref(),
        story.author.as_ref(),
    )
    .with_published_at(hn_created_at_item(story))
    .with_fields(json!({ "link": story.url }))
    .with_counts(json!({ "points": story.points }));
    match story.children {
        Some(_) => with_comment_hint(entry, count_hn_comments(story)),
        None => entry,
    }
}

/// A whole thread: the story text (when it has any) and every comment, depth first.
pub(super) fn thread_item(id: i64, story: &HackerNewsItem) -> Item {
    let story_id = story.id.unwrap_or(id);
    let mut item = story_entry(story_id, story);
    let text = html_to_text(story.text.as_deref().unwrap_or(""));
    if !text.trim().is_empty() {
        item.blocks
            .push(Block::new(format!("{story_id}"), "post", text));
    } else if let Some(title) = story.title.as_ref().filter(|t| !t.is_empty()) {
        item.blocks
            .push(Block::new(format!("{story_id}"), "post", title.clone()));
    }
    append_comments(story, story_id, 0, &mut item.blocks);
    item
}

/// One search page: `continue` while Algolia has another page; `exhausted` on its last page; a
/// listing Algolia cut short (it serves at most 1000 hits per query) or one whose answer does
/// not say where it ends is a partial `limit`.
pub(super) fn search_page(
    items: Vec<Item>,
    hits_per_page: i64,
    result: &AlgoliaSearchResponse,
    cursor_for: impl Fn(i64) -> Option<String>,
) -> ItemsPage {
    let (Some(pages), Some(current)) = (result.nb_pages, result.page) else {
        return ItemsPage::stopped(items, Listing::Feed, crate::item::StopReason::Limit);
    };
    if current + 1 < pages {
        return match cursor_for(current + 1) {
            Some(cursor) => ItemsPage::new(items, Some(cursor), Listing::Feed),
            None => ItemsPage::stopped(items, Listing::Feed, crate::item::StopReason::Limit),
        };
    }
    let cut_short = result
        .nb_hits
        .is_some_and(|hits| hits > pages.saturating_mul(hits_per_page));
    if cut_short {
        ItemsPage::stopped(items, Listing::Feed, crate::item::StopReason::Limit)
    } else {
        ItemsPage::new(items, None, Listing::Feed)
    }
}

/// A listing call that failed: what was read before, then the typed failure.
pub(super) fn failed_page(items: Vec<Item>, error: &HnFetchError) -> ItemsPage {
    ItemsPage::failed(items, Listing::Feed, error.to_get_error())
}

/// A get that failed for a reason that says nothing about the thread (a timeout, a 5xx, a rate
/// limit, a 4xx): the key fails, it is not gone.
pub(super) fn failed_thread(id: i64, error: &HnFetchError) -> ItemsBatch {
    let mut batch = ItemsBatch::default();
    batch.failed.insert(thread_key(id), error.to_get_error());
    batch
}

/// The thread's answer when the comment index (Algolia) says 404. That alone proves nothing: the
/// index lags and a 404 is also what a hiccup looks like. The official API decides:
/// a story it marks `deleted` or `dead` is gone; an id it has no record of is a permanent
/// `not_found` (never gone, because this connector never saw it); a story it still serves is a
/// transient `index_lag`; and if the official API cannot be read the answer stays transient.
pub(super) fn absent_thread(
    id: i64,
    index: &HnFetchError,
    official: Result<Option<serde_json::Value>, HnFetchError>,
) -> ItemsBatch {
    let key = thread_key(id);
    let mut batch = ItemsBatch::default();
    let failure = |class, code: &str, message: String| GetError {
        class,
        retry_after_s: None,
        code: Some(code.to_string()),
        message: Some(message),
    };
    match official {
        Ok(Some(record))
            if ["deleted", "dead"]
                .iter()
                .any(|flag| record.get(*flag).and_then(|v| v.as_bool()) == Some(true)) =>
        {
            batch.gone.push(key);
        }
        Ok(Some(_)) => {
            batch.failed.insert(
                key,
                failure(
                    GetErrorClass::Transient,
                    "index_lag",
                    "the comment index has no record of a story the official API serves".into(),
                ),
            );
        }
        Ok(None) => {
            batch.failed.insert(
                key,
                failure(
                    GetErrorClass::Permanent,
                    "not_found",
                    "no such item at Hacker News".into(),
                ),
            );
        }
        Err(other) => {
            let mut error = other.to_get_error();
            if error.class == GetErrorClass::Permanent {
                error.class = GetErrorClass::Transient;
            }
            error.code = Some("not_found_unconfirmed".into());
            error.message = Some(format!(
                "the comment index answered {}; the official API could not confirm: {}",
                index.status().map(|s| s.to_string()).unwrap_or_default(),
                error.message.unwrap_or_default()
            ));
            batch.failed.insert(key, error);
        }
    }
    batch
}

/// What this connector gives an index. The kind is the thread; its list is `list_threads` and
/// its get is `get_thread`, both taking `output_format: "item_v2"`.
///
/// The comment count is a change hint, never proof: a listing entry carries it as `marker` and
/// `counts.comments`, a changed value means re-read, and an equal value does not mean the text is
/// unchanged (stories and comments can be edited without the count moving). The key is the story
/// id, so a new reply never changes identity.
pub(super) fn description() -> Description {
    let mut fields = crate::item::shared_item_fields();
    fields.extend([
        FieldDescription::item("link", FieldType::String),
        FieldDescription::item("points", FieldType::Number).count(),
        FieldDescription::item("comments", FieldType::Number).count(),
        FieldDescription::passage("depth", FieldType::Number),
    ]);
    Description::new(
        "hackernews",
        vec![KindDescription {
            kind: "thread".to_string(),
            identity: "hackernews:item:<story id>".to_string(),
            listing: Listing::Feed,
            // A story's text can be edited and its comments change; either shows as `edited`
            // when the comment-count hint moves, and the hint never proves the text unchanged.
            change_types: vec![ChangeType::Created, ChangeType::Edited, ChangeType::Deleted],
            get_batch_max: 1,
            scopes: vec!["feed".to_string()],
            list_tool: "list_threads".to_string(),
            get_tool: "get_thread".to_string(),
            fields,
            shape: Some(Shape::Conversation),
            auth: Some(AuthHint {
                kind: AuthKind::Public,
                provider: None,
                scopes: Vec::new(),
            }),
            delta: None,
            // New comments move the count; an edited comment or title, or one comment deleted
            // and one added, does not. A re-read is one request per thread.
            recheck_interval_s: Some(DAY_S),
            rate: None,
            acl: Some(AclScope::None),
        }],
    )
}

fn append_comments(node: &HackerNewsItem, story_id: i64, depth: i64, blocks: &mut Vec<Block>) {
    for child in node.children.as_deref().unwrap_or(&[]) {
        if !matches!(child.r#type, Some(ItemType::Comment)) {
            continue;
        }
        let Some(id) = child.id else { continue };
        let text = html_to_text(child.text.as_deref().unwrap_or(""));
        if !text.trim().is_empty() {
            let mut block = Block::new(id.to_string(), "comment", text);
            block.url = Some(thread_url(id));
            block.author = child.author.as_deref().filter(|n| !n.is_empty()).map(user);
            block.published_at = hn_created_at_item(child);
            let parent = child.parent_id.unwrap_or(story_id).to_string();
            if blocks.iter().any(|b| b.id == parent) {
                block.parent = Some(parent);
            }
            block.fields = crate::item::fields(json!({ "depth": depth }));
            block.counts = crate::item::counts(json!({ "points": child.points }));
            blocks.push(block);
        }
        append_comments(child, story_id, depth.saturating_add(1), blocks);
    }
}
