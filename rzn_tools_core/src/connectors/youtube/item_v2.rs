//! YouTube in `rzn.item/v2`: one item per video, one transcript block per caption segment with its
//! time range, and the chapter as the block's `path`.

use super::{
    is_relative_time, parse_video_date, ListEnd, ListSource, ListVideosInput, ListVideosOutput,
    SearchResultItem, TimedTextSegment, VideoChapter, YouTubeVideoDetails,
};
use crate::item::{
    shared_item_fields, At, Block, ChangeType, Description, FieldDescription, FieldType, GetError,
    GetErrorClass, Item, ItemsBatch, ItemsPage, KindDescription, Listing, Party, StopReason,
    Truncated, DAY_S,
};
use serde_json::json;

pub(super) fn video_key(video_id: &str) -> String {
    format!("youtube:video:{video_id}")
}

fn channel_party(name: &str, channel_id: Option<&str>) -> Party {
    let mut party = Party::named(name);
    if let Some(id) = channel_id.filter(|id| !id.is_empty()) {
        party = party
            .with_id(id)
            .with_url(format!("https://www.youtube.com/channel/{id}"));
    }
    party
}

/// A get's answer for a video YouTube will not play. Only `video_gone` (YouTube says the video
/// no longer exists) answers `gone`. Everything else is a failure of this key: a private video, a
/// regional block and an age gate are access, not deletion. A blocked address and a bot check are
/// `rate_limited`: they say nothing about the video, so it stays owed and spends no attempt.
pub(super) fn unplayable_answer(video_id: &str, code: &str, reason: &str) -> ItemsBatch {
    let key = video_key(video_id);
    let mut batch = ItemsBatch::default();
    if code == "video_gone" {
        batch.gone.push(key);
        return batch;
    }
    let class = match code {
        "ip_blocked" | "bot_check" => GetErrorClass::RateLimited,
        "video_unplayable" | "video_unavailable" => GetErrorClass::Transient,
        _ => GetErrorClass::Permanent,
    };
    batch.failed.insert(
        key,
        GetError {
            class,
            retry_after_s: None,
            code: Some(code.to_string()),
            message: Some(reason.to_string()),
        },
    );
    batch
}

/// A get's answer for a playable video: the item, or, when it has no captions to read yet, a
/// failure of its key. Captions arrive late and can be switched on, so the video stays owed
/// (`transient`); it is never `gone`.
pub(super) fn video_answer(
    video_id: &str,
    info: &YouTubeVideoDetails,
    transcript: Result<(&[TimedTextSegment], &str, bool), &str>,
) -> Result<Item, ItemsBatch> {
    let item = video_item(video_id, info, transcript);
    let Some(truncated) = &item.truncated else {
        return Ok(item);
    };
    let reason = truncated
        .reason
        .strip_prefix("transcript_unavailable:")
        .unwrap_or(&truncated.reason);
    let (class, code) = match reason {
        "ip_blocked" => (GetErrorClass::RateLimited, "ip_blocked"),
        "bot_check" => (GetErrorClass::RateLimited, "bot_check"),
        "upstream_request_failed" => (GetErrorClass::Transient, "upstream_request_failed"),
        "request_limit" => (GetErrorClass::Transient, "request_limit"),
        // Captions that YouTube lists but sends empty, unlike a video that has none.
        "empty_transcript" => (GetErrorClass::Transient, "empty_transcript"),
        _ => (GetErrorClass::Transient, "captions_unavailable"),
    };
    let mut batch = ItemsBatch::default();
    batch.failed.insert(
        item.key.clone(),
        GetError {
            class,
            retry_after_s: None,
            code: Some(code.to_string()),
            message: Some(reason.to_string()),
        },
    );
    Err(batch)
}

/// A playable channel video without captions. Never invent a time range.
pub(super) fn description_item(video_id: &str, info: &YouTubeVideoDetails) -> Item {
    let mut item = video_item(video_id, info, Err("transcripts_disabled"))
        .with_fields(json!({"captions": "description_only"}));
    item.truncated = None;
    let text = format!("{}\n\n{}", info.title, info.description);
    item.blocks
        .push(Block::new("about", "description", text.trim()));
    item
}

/// The full item for one video. `transcript` is the fetched caption track, or the reason it could
/// not be fetched; without one the item says it is truncated, so an index does not take it.
pub(super) fn video_item(
    video_id: &str,
    info: &YouTubeVideoDetails,
    transcript: Result<(&[TimedTextSegment], &str, bool), &str>,
) -> Item {
    // Only the watch page gives a date. A video read while YouTube refuses that page has none, and
    // `published_at` stays absent: never the time of the read, nor a label.
    let published_at = info
        .publish_date
        .as_deref()
        .and_then(parse_video_date)
        .or_else(|| info.upload_date.as_deref().and_then(parse_video_date));
    let channel = channel_party(&info.channel_name, Some(&info.channel_id));
    let mut item = Item::new(
        video_key(video_id),
        "video",
        format!("https://www.youtube.com/watch?v={video_id}"),
    )
    .public()
    .with_title(info.title.clone())
    .with_author(channel.clone())
    .with_published_at(published_at)
    .with_published_in(channel)
    .with_fields(json!({
        "description": info.description,
        "duration_s": info.duration_seconds,
        "tags": info.keywords,
        "is_live": info.is_live_content,
    }))
    .with_counts(json!({ "views": info.view_count }));

    match transcript {
        Ok((segments, language, generated)) => {
            item = item.with_fields(json!({
                "language": language,
                "captions": if generated { "generated" } else { "manual" },
            }));
            item.blocks = transcript_blocks(segments, &info.chapters);
            if item.blocks.is_empty() {
                item.truncated = Some(Truncated {
                    reason: "transcript_unavailable:empty_transcript".to_string(),
                    returned_blocks: 0,
                    total_blocks_hint: None,
                });
            }
        }
        Err(reason) => {
            item.truncated = Some(Truncated {
                reason: format!("transcript_unavailable:{reason}"),
                returned_blocks: 0,
                total_blocks_hint: None,
            });
        }
    }
    item
}

/// One block per caption segment, in order, each with its time range and the chapter it falls in.
pub(super) fn transcript_blocks(
    segments: &[TimedTextSegment],
    chapters: &[VideoChapter],
) -> Vec<Block> {
    segments
        .iter()
        .filter(|segment| !segment.text.trim().is_empty())
        .enumerate()
        .map(|(index, segment)| {
            let mut block = Block::new(format!("t{index}"), "transcript", segment.text.clone());
            block.at = Some(At::Time {
                start_ms: segment.start_ms,
                end_ms: segment.start_ms.saturating_add(segment.duration_ms),
            });
            if let Some(chapter) = chapter_at(chapters, segment.start_ms) {
                block.path = vec![chapter.title.clone()];
                block
                    .fields
                    .insert("chapter".to_string(), json!(chapter.title));
            }
            block
        })
        .collect()
}

fn chapter_at(chapters: &[VideoChapter], start_ms: u64) -> Option<&VideoChapter> {
    let start_s = i64::try_from(start_ms / 1000).unwrap_or(i64::MAX);
    chapters
        .iter()
        .rev()
        .find(|chapter| i64::from(chapter.start_time) <= start_s)
}

/// YouTube's listings date a video with a label ("2 weeks ago"), which is not a time.
fn is_relative_label(raw: &str) -> bool {
    is_relative_time(raw) || raw.trim().eq_ignore_ascii_case("live")
}

/// An exact date becomes `published_at`; a relative label is kept as a label with the time it
/// was read; anything else stays absent.
fn with_listed_date(item: Item, raw: Option<&str>, observed_at: &str) -> Item {
    match raw.map(str::trim).filter(|raw| !raw.is_empty()) {
        Some(raw) if is_relative_label(raw) => item.with_published_label(raw, observed_at),
        Some(raw) => item.with_published_at(parse_video_date(raw)),
        None => item,
    }
}

/// One page of a playlist or channel listing, ended the way the walk ended.
pub(super) fn listing_page(
    input_listing: Listing,
    out: &ListVideosOutput,
    end: ListEnd,
) -> ItemsPage {
    let observed_at = chrono::Utc::now().to_rfc3339();
    let items = out
        .entries
        .iter()
        .map(|video| {
            let channel = video
                .channel
                .as_deref()
                .or(video.channel_title.as_deref())
                .or(out.channel_title.as_deref());
            let mut item = Item::new(video_key(&video.id), "video", video.url.clone())
                .public()
                .with_title(video.title.clone())
                .with_fields(json!({ "playlist_title": video.playlist_title }));
            let listed_date = video
                .published_label
                .as_deref()
                .or(video.published_at.as_deref());
            item = with_listed_date(item, listed_date, &observed_at);
            if let Some(name) = channel {
                let party = channel_party(name, video.channel_id.as_deref());
                item = item.with_author(party.clone()).with_published_in(party);
            }
            item
        })
        .collect();
    let mut page = match end {
        ListEnd::Continue(cursor) => ItemsPage::new(items, Some(cursor), input_listing),
        ListEnd::Exhausted => ItemsPage::new(items, None, input_listing),
        ListEnd::Limit => ItemsPage::stopped(items, input_listing, StopReason::Limit),
        ListEnd::Budget => ItemsPage::stopped(items, input_listing, StopReason::Budget),
        ListEnd::Challenge(_) => ItemsPage::stopped(items, input_listing, StopReason::Challenge),
        ListEnd::Error(error) => ItemsPage::failed(items, input_listing, error),
    };
    page.request_limit_reached = out.request_limit_reached;
    page.requests_used = out.requests_used;
    page
}

/// A playlist or a channel's uploads is a `full` listing; a date filter makes it a `feed`.
/// Neither a page size nor a total cap changes that: a capped walk is a partial `full` walk
/// (stop_reason `limit`), not a feed.
pub(super) fn listing_kind(input: &ListVideosInput, source: ListSource) -> Listing {
    let filtered = input.published_after.is_some() || input.published_within_days.is_some();
    match (source, filtered) {
        (_, true) => Listing::Feed,
        (ListSource::Playlist | ListSource::Channel, false) => Listing::Full,
    }
}

/// Search results as a feed. Only videos are items; playlists and channels are scopes.
pub(super) fn search_page(results: &[SearchResultItem]) -> ItemsPage {
    let observed_at = chrono::Utc::now().to_rfc3339();
    let items = results
        .iter()
        .filter_map(|result| match result {
            SearchResultItem::Video(video) => {
                let mut item = Item::new(video_key(&video.id), "video", video.url.clone())
                    .public()
                    .with_title(video.title.clone())
                    .with_fields(json!({ "duration_s": video.duration_seconds }))
                    .with_counts(json!({ "views": video.views }));
                item = with_listed_date(item, video.uploaded_at.as_deref(), &observed_at);
                if !video.channel_name.is_empty() {
                    let party = channel_party(&video.channel_name, None);
                    item = item.with_author(party.clone()).with_published_in(party);
                }
                Some(item)
            }
            SearchResultItem::Playlist(_) | SearchResultItem::Channel(_) => None,
        })
        .collect();
    ItemsPage::new(items, None, Listing::Feed)
}

pub(super) fn description() -> Description {
    let mut fields = shared_item_fields();
    fields.extend([
        FieldDescription::item("description", FieldType::String),
        FieldDescription::item("duration_s", FieldType::Number),
        FieldDescription::item("tags", FieldType::String).list(),
        FieldDescription::item("is_live", FieldType::Boolean),
        FieldDescription::item("language", FieldType::String),
        FieldDescription::item("captions", FieldType::String),
        FieldDescription::item("views", FieldType::Number).count(),
        FieldDescription::passage("chapter", FieldType::String),
    ]);
    Description::new(
        "youtube",
        vec![KindDescription {
            kind: "video".to_string(),
            identity: "youtube:video:<video id>".to_string(),
            listing: Listing::Full,
            // A video is never edited: a regenerated caption track is not a new version.
            change_types: vec![ChangeType::Created, ChangeType::Deleted],
            get_batch_max: 1,
            scopes: vec!["playlist".to_string(), "channel".to_string()],
            list_tool: "list".to_string(),
            get_tool: "get".to_string(),
            fields,
            shape: Some(crate::item::Shape::Transcript),
            auth: Some(crate::item::AuthHint {
                kind: crate::item::AuthKind::Public,
                provider: None,
                scopes: Vec::new(),
            }),
            delta: None,
            // No `edited`, so a video with its transcript is not read again; this bounds the wait
            // for a video still owed its captions. YouTube blocks an address that reads often.
            recheck_interval_s: Some(30 * DAY_S),
            rate: None,
            acl: Some(crate::item::AclScope::None),
        }],
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::item::{item_from_value, item_schema};

    fn details() -> YouTubeVideoDetails {
        YouTubeVideoDetails {
            title: "Sleep".into(),
            description: "About sleep".into(),
            channel_id: "UCabc".into(),
            channel_name: "Parenting Lab".into(),
            publish_date: Some("2026-01-02".into()),
            upload_date: None,
            duration_seconds: 120,
            view_count: 42,
            keywords: vec!["sleep".into(), "infant".into()],
            is_live_content: false,
            chapters: vec![
                VideoChapter {
                    title: "Intro".into(),
                    start_time: 0,
                },
                VideoChapter {
                    title: "Night weaning".into(),
                    start_time: 60,
                },
            ],
        }
    }

    fn segments() -> Vec<TimedTextSegment> {
        vec![
            TimedTextSegment {
                text: "Welcome back.".into(),
                start_ms: 0,
                duration_ms: 2500,
            },
            TimedTextSegment {
                text: "   ".into(),
                start_ms: 2500,
                duration_ms: 100,
            },
            TimedTextSegment {
                text: "Start night weaning at six months.".into(),
                start_ms: 61_000,
                duration_ms: 4000,
            },
        ]
    }

    #[test]
    fn video_item_carries_chapters_and_time_ranges() {
        let segments = segments();
        let item = video_item("vid1", &details(), Ok((&segments, "en", false)));
        let value = serde_json::to_value(&item).unwrap();
        let checked = item_from_value(value.clone()).expect("valid full item");
        assert_eq!(checked.key, "youtube:video:vid1");
        assert_eq!(value["published_at"], "2026-01-02T00:00:00+00:00");
        assert_eq!(value["published_in"]["id"], "UCabc");
        assert_eq!(value["counts"]["views"], 42);
        assert_eq!(value["fields"]["captions"], "manual");
        assert_eq!(value["blocks"].as_array().unwrap().len(), 2);
        assert_eq!(value["blocks"][0]["path"], json!(["Intro"]));
        assert_eq!(
            value["blocks"][0]["at"],
            json!({"time": {"start_ms": 0, "end_ms": 2500}})
        );
        assert_eq!(value["blocks"][1]["path"], json!(["Night weaning"]));
        assert_eq!(value["blocks"][1]["fields"]["chapter"], "Night weaning");
        assert_eq!(value["blocks"][1]["at"]["time"]["start_ms"], 61_000);
        for block in value["blocks"].as_array().unwrap() {
            assert_eq!(block["kind"], "transcript");
            assert!(block["at"]["time"].is_object());
        }
        let required = item_schema()["required"].clone();
        for name in ["key", "kind", "url", "author", "published_in"] {
            assert!(value.get(name).is_some(), "{name} missing");
            assert!(required.as_array().unwrap().iter().any(|v| v == name));
        }
    }

    // TAC-T-0001 A4, at the producer.
    #[test]
    fn a_listed_relative_date_stays_a_label() {
        let base = || {
            Item::new(
                "youtube:video:v",
                "video",
                "https://www.youtube.com/watch?v=v",
            )
        };
        let observed = "2026-12-20T09:00:00+00:00";
        let relative = with_listed_date(base(), Some("Streamed 2 weeks ago"), observed);
        assert_eq!(relative.published_at, None);
        assert_eq!(relative.fields["published_label"], "Streamed 2 weeks ago");
        assert_eq!(relative.fields["published_label_observed_at"], observed);
        let exact = with_listed_date(base(), Some("2026-01-02"), observed);
        assert_eq!(
            exact.published_at.as_deref(),
            Some("2026-01-02T00:00:00+00:00")
        );
        assert!(exact.fields.is_empty());
        let unknown = with_listed_date(base(), None, observed);
        assert!(unknown.published_at.is_none() && unknown.fields.is_empty());
    }

    #[test]
    fn channel_description_is_text_without_a_fake_timestamp() {
        let item = description_item("abcdefghijk", &details());
        item.check().unwrap();
        assert_eq!(item.key, "youtube:video:abcdefghijk");
        assert_eq!(item.fields["captions"], "description_only");
        assert_eq!(item.blocks[0].text, "Sleep\n\nAbout sleep");
        assert!(item.blocks[0].at.is_none());
        assert!(item.truncated.is_none());
    }

    // TAC-T-0002 A4.
    #[test]
    fn unavailable_captions_remain_owed_rather_than_gone() {
        use crate::item::get_answer_from_value;
        for reason in ["transcripts_disabled", "no_english_transcript"] {
            let batch = video_answer("vid1", &details(), Err(reason)).unwrap_err();
            let answer = get_answer_from_value(serde_json::to_value(&batch).unwrap()).unwrap();
            assert!(
                answer.gone.is_empty(),
                "{reason}: a video without captions is not gone"
            );
            assert!(
                answer.items.is_empty(),
                "{reason}: no bodiless item is delivered"
            );
            let failure = &answer.failed["youtube:video:vid1"];
            assert_eq!(
                failure.class,
                GetErrorClass::Transient,
                "{reason}: retried later"
            );
            assert_eq!(failure.code.as_deref(), Some("captions_unavailable"));
            assert_eq!(failure.message.as_deref(), Some(reason));
        }
        // Captions that came back empty say so.
        let empty = video_answer("vid1", &details(), Ok((&[], "en", true))).unwrap_err();
        assert_eq!(
            empty.failed["youtube:video:vid1"].code.as_deref(),
            Some("empty_transcript")
        );
        // Captions refused by the bot check are owed under its name, not as missing captions.
        let refused = video_answer("vid1", &details(), Err("bot_check")).unwrap_err();
        let failure = &refused.failed["youtube:video:vid1"];
        assert_eq!(failure.class, GetErrorClass::RateLimited);
        assert_eq!(failure.code.as_deref(), Some("bot_check"));
        // Once captions exist the same key answers the item.
        let segments = segments();
        let item = video_answer("vid1", &details(), Ok((&segments, "en", true))).unwrap();
        assert_eq!(item.key, "youtube:video:vid1");

        // Only YouTube saying the video no longer exists is gone.
        let gone = unplayable_answer("vid1", "video_gone", "Video unavailable");
        assert_eq!(gone.gone, vec!["youtube:video:vid1".to_string()]);
        assert!(gone.failed.is_empty());
        for (code, class) in [
            ("video_private", GetErrorClass::Permanent),
            ("geo_blocked", GetErrorClass::Permanent),
            ("age_restricted", GetErrorClass::Permanent),
            ("ip_blocked", GetErrorClass::RateLimited),
            ("bot_check", GetErrorClass::RateLimited),
            ("video_unplayable", GetErrorClass::Transient),
        ] {
            let batch = unplayable_answer("vid1", code, "reason");
            assert!(batch.gone.is_empty(), "{code} is not a deletion");
            assert_eq!(batch.failed["youtube:video:vid1"].class, class, "{code}");
        }
    }

    #[test]
    fn a_video_without_a_date_keeps_it_absent() {
        let mut info = details();
        info.publish_date = None;
        let segments = segments();
        let item = video_item("vid1", &info, Ok((&segments, "en", false)));
        assert_eq!(item.published_at, None);
        item.check().expect("a full item needs no date");
    }

    #[test]
    fn description_lists_identity_scopes_and_fields() {
        let value = serde_json::to_value(description()).unwrap();
        assert_eq!(value["type"], "rzn.describe/v2");
        let kind = &value["kinds"][0];
        assert_eq!(kind["identity"], "youtube:video:<video id>");
        assert_eq!(kind["scopes"], json!(["playlist", "channel"]));
        assert_eq!(kind["change_types"], json!(["created", "deleted"]));
        let fields = kind["fields"].as_array().unwrap();
        assert!(fields
            .iter()
            .any(|f| f["name"] == "views" && f["changes"] == true));
        assert!(fields
            .iter()
            .any(|f| f["name"] == "chapter" && f["of"] == "passage"));
    }
}
