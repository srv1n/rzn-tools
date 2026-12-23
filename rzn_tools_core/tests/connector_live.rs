//! Live acquisition checks for the kit connectors: list, get, batch and delta against a real test
//! account, held to the backend's `source-acquisition-standard`. Run by hand (`--ignored`), never
//! in CI, and only on an account made for testing: it reads that account's messages.
//!
//! Credentials come from the environment and are never printed: `RZN_SLACK_E2E_BOT_TOKEN`;
//! `RZN_DISCORD_E2E_BOT_TOKEN` and `RZN_DISCORD_E2E_GUILD_ID`. It prints keys, counts and
//! verdicts, never message text or names.
//!
//! `RZN_LIVE_STATE=<dir>` proves the delta in two runs: the first writes a baseline there; change
//! the account (post, reply, edit, delete); the second compares the delta since the baseline with
//! a full walk, and names each change that only one of them saw.
#![allow(dead_code, unused_imports)]

use rmcp::model::CallToolRequestParam;
use rzn_tools_core::auth::AuthDetails;
use rzn_tools_core::item::{
    get_answer_from_value, items_page_from_value, Description, GetErrorClass, Item, ItemsBatch,
    PageMode, StopReason, Walk, WalkEnd, WalkStep,
};
use rzn_tools_core::Connector;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

/// Keys read one by one and in batches; enough to compare the two, within a minute at Slack's pace.
const SAMPLE: usize = 10;
const MAX_PAGES: usize = 500;

#[cfg(feature = "slack")]
#[tokio::test]
#[ignore = "reads the test workspace of RZN_SLACK_E2E_BOT_TOKEN"]
async fn live_slack() {
    use rzn_tools_core::connectors::slack::SlackConnector;
    let connector = SlackConnector::new(token(&env("RZN_SLACK_E2E_BOT_TOKEN")))
        .await
        .expect("slack connector");
    let refused = SlackConnector::new(token("not-a-token"))
        .await
        .expect("slack connector");
    let absent = |item: &Item| {
        let scope = item.key.rsplitn(3, ':').last().unwrap_or_default();
        format!("{scope}:thread:1000000000.000000")
    };
    check("slack", &connector, &refused, json!({}), &absent).await;
}

#[cfg(feature = "discord")]
#[tokio::test]
#[ignore = "reads the test server of RZN_DISCORD_E2E_BOT_TOKEN"]
async fn live_discord() {
    use rzn_tools_core::connectors::discord::DiscordConnector;
    let guild = env("RZN_DISCORD_E2E_GUILD_ID");
    let connector = DiscordConnector::new(token(&env("RZN_DISCORD_E2E_BOT_TOKEN")))
        .await
        .expect("discord connector");
    let refused = DiscordConnector::new(token("not-a-token"))
        .await
        .expect("discord connector");
    let absent = |_: &Item| format!("discord:{guild}:thread:1000000000000000000");
    check(
        "discord",
        &connector,
        &refused,
        json!({ "guild_id": guild }),
        &absent,
    )
    .await;
}

fn env(name: &str) -> String {
    std::env::var(name)
        .ok()
        .filter(|value| !value.trim().is_empty())
        .unwrap_or_else(|| panic!("set {name} (from the env file, never on the command line)"))
}

fn token(value: &str) -> AuthDetails {
    let mut auth = AuthDetails::new();
    auth.insert("token".into(), value.trim().into());
    auth
}

/// What the first run leaves for the second.
#[derive(Serialize, Deserialize)]
struct Baseline {
    state: String,
    markers: BTreeMap<String, String>,
    /// A hash of each sampled item's text, to catch an edit the marker does not show.
    texts: BTreeMap<String, String>,
}

struct Report {
    connector: String,
    rows: Vec<(String, bool, String)>,
}

impl Report {
    fn row(&mut self, check: &str, met: bool, observed: impl Into<String>) {
        let observed = observed.into().replace('|', "/").replace('\n', " ");
        self.rows.push((check.into(), met, observed));
    }

    fn print(&self) {
        println!("\n## {}\n\n| Check | Result | Observed |", self.connector);
        println!("| --- | --- | --- |");
        for (check, met, observed) in &self.rows {
            let result = if *met { "met" } else { "GAP" };
            println!("| {check} | {result} | {observed} |");
        }
    }
}

struct Listed {
    items: BTreeMap<String, Item>,
    removed: BTreeSet<String>,
    pages: usize,
    repeated: usize,
    modes: BTreeSet<bool>,
    state: Option<String>,
    end: Result<WalkEnd, String>,
}

async fn call(connector: &dyn Connector, tool: &str, args: Value) -> Result<Value, String> {
    connector
        .call_tool(CallToolRequestParam {
            name: tool.to_string().into(),
            arguments: args.as_object().cloned(),
        })
        .await
        .map_err(|error| error.to_string())?
        .structured_content
        .ok_or_else(|| "no structured content".into())
}

/// Follows a listing the way the platform does ([`Walk`]).
async fn list(connector: &dyn Connector, args: &Value) -> Listed {
    let mut listed = Listed {
        items: BTreeMap::new(),
        removed: BTreeSet::new(),
        pages: 0,
        repeated: 0,
        modes: BTreeSet::new(),
        state: None,
        end: Err("not read".into()),
    };
    let mut walk = Walk::new(MAX_PAGES);
    let mut args = args.clone();
    loop {
        let page = match call(connector, "list", args.clone())
            .await
            .and_then(items_page_from_value)
        {
            Ok(page) => page,
            Err(error) => {
                listed.end = Err(error);
                return listed;
            }
        };
        listed.pages += 1;
        listed.modes.insert(page.mode == Some(PageMode::Delta));
        let step = walk.accept(&page);
        listed.state = page.state;
        listed.removed.extend(page.removed);
        for item in page.items {
            listed.repeated += usize::from(listed.items.insert(item.key.clone(), item).is_some());
        }
        match step {
            WalkStep::Next(cursor) => args["cursor"] = json!(cursor),
            WalkStep::Done(end) => {
                listed.end = Ok(end);
                return listed;
            }
        }
    }
}

async fn get(connector: &dyn Connector, args: Value) -> Result<ItemsBatch, String> {
    call(connector, "get", args)
        .await
        .and_then(get_answer_from_value)
}

fn markers(items: &BTreeMap<String, Item>) -> BTreeMap<String, String> {
    items
        .iter()
        .map(|(key, item)| (key.clone(), item.marker.clone().unwrap_or_default()))
        .collect()
}

fn text_hash(item: &Item) -> String {
    use std::hash::{DefaultHasher, Hash, Hasher};
    let mut hasher = DefaultHasher::new();
    for block in &item.blocks {
        (&block.id, &block.text).hash(&mut hasher);
    }
    format!("{:016x}", hasher.finish())
}

/// (created, edited) of `now` against `before`.
fn diff(
    before: &BTreeMap<String, String>,
    now: &BTreeMap<String, String>,
) -> (BTreeSet<String>, BTreeSet<String>) {
    let created = now.keys().filter(|key| !before.contains_key(*key));
    let edited = now
        .iter()
        .filter(|(key, marker)| before.get(*key).is_some_and(|was| was != *marker));
    (
        created.cloned().collect(),
        edited.map(|(key, _)| key.clone()).collect(),
    )
}

async fn check(
    name: &str,
    connector: &dyn Connector,
    refused: &dyn Connector,
    scope: Value,
    absent: &dyn Fn(&Item) -> String,
) {
    let mut report = Report {
        connector: name.into(),
        rows: Vec::new(),
    };
    let described = call(connector, "describe", json!({}))
        .await
        .expect("describe");
    let description: Description = serde_json::from_value(described).expect("a description");
    let batch_max = description.kinds[0].get_batch_max as usize;

    // List.
    let full = list(connector, &scope).await;
    let end = match &full.end {
        Ok(end) => end.clone(),
        Err(error) => {
            report.row("list: full walk", false, error.clone());
            report.print();
            panic!("{name}: the full walk failed, so nothing else can be checked");
        }
    };
    report.row(
        "list: a walk of the whole account ends `exhausted`",
        end.stop_reason == StopReason::Exhausted && full.repeated == 0,
        format!(
            "{} pages, {} items, {} listed twice, stop_reason {}, {}",
            full.pages,
            full.items.len(),
            full.repeated,
            end.stop_reason.as_str(),
            end.problem.as_deref().unwrap_or("no problem")
        ),
    );
    report.row(
        "list: the last page carries the delta state",
        full.state.is_some(),
        if full.state.is_some() { "yes" } else { "no" },
    );
    // Only a listing that names its channels can prove an absence.
    let channels: BTreeSet<String> = full
        .items
        .values()
        .filter_map(|item| item.acl.as_ref()?.inherited_from.clone())
        .collect();
    let mut named = scope.clone();
    named["channels"] = json!(channels);
    let named = list(connector, &named).await;
    let (created, edited) = diff(&markers(&named.items), &markers(&full.items));
    report.row(
        "list: a walk that names its channels is complete, with the same keys",
        matches!(&named.end, Ok(end) if end.complete) && created.is_empty() && edited.is_empty(),
        format!(
            "{} channels named, {} items, {}, {} keys only without names",
            channels.len(),
            named.items.len(),
            match &named.end {
                Ok(end) => format!("complete {}, {}", end.complete, end.stop_reason.as_str()),
                Err(error) => error.clone(),
            },
            created.len()
        ),
    );
    let again = list(connector, &scope).await;
    let (created, edited) = diff(&markers(&full.items), &markers(&again.items));
    let lost = full.items.keys().filter(|k| !again.items.contains_key(*k));
    let lost = lost.count();
    report.row(
        "list: an unchanged account lists the same keys and markers",
        again.end.is_ok() && created.is_empty() && edited.is_empty() && lost == 0,
        format!(
            "{} new, {} changed, {lost} lost",
            created.len(),
            edited.len()
        ),
    );
    let mut small = scope.clone();
    small["limit"] = json!(1);
    let mut largest = 0;
    let mut walk = Walk::new(20);
    while let Ok(page) = call(connector, "list", small.clone())
        .await
        .and_then(items_page_from_value)
    {
        largest = largest.max(page.items.len());
        match walk.accept(&page) {
            WalkStep::Next(cursor) if largest <= 1 => small["cursor"] = json!(cursor),
            _ => break,
        }
    }
    report.row(
        "list: page size is honoured",
        largest <= 1,
        format!("limit 1 returned up to {largest} items on a page"),
    );
    let failed = call(refused, "list", scope.clone())
        .await
        .and_then(items_page_from_value);
    report.row(
        "list: a refused credential is a page that stops `auth`",
        matches!(&failed, Ok(page) if page.stop_reason == StopReason::Auth),
        match &failed {
            Ok(page) => format!("stop_reason {}", page.stop_reason.as_str()),
            Err(error) => format!("tool error: {error}"),
        },
    );

    // Get, one key at a time.
    let sample: Vec<String> = full.items.keys().take(SAMPLE).cloned().collect();
    let mut single = BTreeMap::new();
    let mut problems = Vec::new();
    for key in &sample {
        match get(connector, json!({ "item_ref": key })).await {
            Ok(batch) if batch.items.len() == 1 => {
                let item = batch.items[0].clone();
                if item.key != *key || item.marker != full.items[key].marker {
                    problems.push(format!("{key}: another key or marker than listed"));
                }
                if item.acl.is_none() {
                    problems.push(format!("{key}: no acl"));
                }
                single.insert(key.clone(), item);
            }
            Ok(batch) => problems.push(format!(
                "{key}: gone {}, failed {:?}",
                batch.gone.len(),
                batch.failed.get(key).map(|error| error.class)
            )),
            Err(error) => problems.push(format!("{key}: {error}")),
        }
    }
    report.row(
        "get: each listed key answers a whole item at the listed marker",
        !sample.is_empty() && problems.is_empty(),
        format!("{} of {} keys; {problems:?}", single.len(), sample.len()),
    );

    // Batch.
    let mut batched = BTreeMap::new();
    let mut calls = 0;
    for keys in sample.chunks(batch_max) {
        calls += 1;
        if let Ok(batch) = get(connector, json!({ "item_refs": keys })).await {
            batched.extend(batch.items.into_iter().map(|item| (item.key.clone(), item)));
        }
    }
    report.row(
        "batch: the same answers as one key at a time",
        !sample.is_empty() && batched == single,
        format!(
            "{} items in {calls} calls of at most {batch_max}",
            batched.len()
        ),
    );
    if let Some(first) = full.items.values().next() {
        let missing = absent(first);
        let keys = json!({ "item_refs": [first.key, missing, "not-a-key"] });
        match get(connector, keys).await {
            Ok(batch) => {
                let bad = batch.failed.get("not-a-key").map(|error| error.class);
                report.row(
                    "batch: a bad key and an absent key fail alone",
                    batch.items.len() == 1
                        && batch.gone == [missing.clone()]
                        && bad == Some(GetErrorClass::Permanent),
                    format!(
                        "{} item; absent key {}; bad key {bad:?}",
                        batch.items.len(),
                        if batch.gone.contains(&missing) {
                            "gone".into()
                        } else {
                            format!("{:?}", batch.failed.get(&missing))
                        }
                    ),
                );
            }
            Err(error) => report.row(
                "batch: a bad key and an absent key fail alone",
                false,
                error,
            ),
        }
    }
    let too_many = vec!["not-a-key"; batch_max + 1];
    let over = get(connector, json!({ "item_refs": too_many })).await;
    report.row(
        "batch: more keys than declared is refused",
        over.is_err(),
        format!("{} keys", batch_max + 1),
    );

    // Delta.
    let since = full.state.clone().unwrap_or_default();
    let mut delta_args = scope.clone();
    delta_args["since"] = json!(since);
    let delta = list(connector, &delta_args).await;
    let (created, edited) = diff(&markers(&full.items), &markers(&delta.items));
    report.row(
        "delta: nothing changed, nothing new",
        delta.end.is_ok()
            && delta.modes == BTreeSet::from([true])
            && created.is_empty()
            && edited.is_empty()
            && delta.removed.is_empty(),
        format!(
            "{} items relisted, {} new, {} changed, {} removed, delta mode {:?}",
            delta.items.len(),
            created.len(),
            edited.len(),
            delta.removed.len(),
            delta.modes
        ),
    );
    let later = |state: &Option<String>| state.as_deref().and_then(|s| s.parse::<f64>().ok());
    report.row(
        "delta: the state moves on",
        later(&delta.state) > later(&full.state),
        if delta.state.is_some() { "yes" } else { "no" },
    );

    let texts: BTreeMap<String, String> = single
        .iter()
        .map(|(key, item)| (key.clone(), text_hash(item)))
        .collect();
    if let Some(dir) = std::env::var_os("RZN_LIVE_STATE").map(PathBuf::from) {
        let path = dir.join(format!("{name}.json"));
        match std::fs::read_to_string(&path) {
            Ok(text) => {
                let before: Baseline = serde_json::from_str(&text).expect("the baseline");
                let deletes = description
                    .kinds
                    .iter()
                    .all(|kind| kind.delta.is_some_and(|delta| delta.deletes));
                changes(&mut report, connector, &scope, &before, &full, deletes).await;
            }
            Err(_) => {
                let baseline = Baseline {
                    state: since,
                    markers: markers(&full.items),
                    texts,
                };
                std::fs::create_dir_all(&dir).expect("the state directory");
                std::fs::write(&path, serde_json::to_string_pretty(&baseline).unwrap())
                    .expect("the baseline is written");
                println!("{name}: baseline written; change the account, then run again");
            }
        }
    }
    report.print();
    let gaps = report.rows.iter().filter(|(_, met, _)| !met).count();
    assert_eq!(gaps, 0, "{name}: {gaps} gaps, listed above");
}

/// The second run: what the delta since the baseline shows against what a full walk shows. A
/// connector that declares no delta deletes owes none; the full walk alone shows those.
async fn changes(
    report: &mut Report,
    connector: &dyn Connector,
    scope: &Value,
    before: &Baseline,
    full: &Listed,
    deletes: bool,
) {
    let mut args = scope.clone();
    args["since"] = json!(before.state);
    let delta = list(connector, &args).await;
    let now = markers(&full.items);
    let (created, edited) = diff(&before.markers, &now);
    let removed: BTreeSet<String> = before
        .markers
        .keys()
        .filter(|key| !now.contains_key(*key))
        .cloned()
        .collect();
    let (delta_created, delta_edited) = diff(&before.markers, &markers(&delta.items));
    for (what, walked, seen) in [
        ("created", &created, &delta_created),
        ("edited", &edited, &delta_edited),
        ("removed", &removed, &delta.removed),
    ] {
        let owed = what != "removed" || deletes;
        report.row(
            &format!("delta: {what} keys match the full walk"),
            if owed {
                walked == seen
            } else {
                seen.is_empty()
            },
            format!(
                "full walk {walked:?}; delta {seen:?}{}",
                if owed { "" } else { "; none declared" }
            ),
        );
    }
    // An edit the marker does not show is found only by a recheck.
    let mut hidden = Vec::new();
    for (key, was) in &before.texts {
        if now.get(key) != before.markers.get(key) {
            continue;
        }
        if let Ok(batch) = get(connector, json!({ "item_ref": key })).await {
            hidden.extend(
                batch
                    .items
                    .iter()
                    .filter(|item| text_hash(item) != *was)
                    .map(|item| item.key.clone()),
            );
        }
    }
    report.row(
        "marker: every text change moves it",
        hidden.is_empty(),
        format!("changed text under an unchanged marker: {hidden:?}"),
    );
}
