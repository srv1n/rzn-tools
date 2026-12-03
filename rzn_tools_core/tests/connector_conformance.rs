//! The connector kit's conformance checks (backend `docs/plans/source-network/connector-kit-spec.md`
//! section 6). A connector adds `conformance!(<feature>, <name>);` below, its recorded fixtures under
//! `tests/fixtures/<name>/` and a `scenario.json` naming its calls and expectations. Replay needs no
//! network and no credentials. `RZN_BLESS=1` rewrites the golden items (`items/`).
//!
//! C1 describe · C2 paging · C3 delta · C4 deletes · C5 shape · C6 golden · C7 permissions
//! (widening, narrowing, unreadable, group members) · C8 rate · C9 fixture hygiene.
#![cfg_attr(
    not(any(
        feature = "slack",
        feature = "discord",
        // new-connector: feature
    )),
    expect(dead_code, reason = "the harness runs only with a kit connector's feature")
)]

use rmcp::model::CallToolRequestParam;
use rzn_tools_core::connectors::replay_connector;
use rzn_tools_core::item::{
    description_schema, get_answer_from_value, item_schema, items_page_from_value, AclScope,
    Description, GetErrorClass, Item, ItemsBatch, ItemsPage, PrincipalKind, Shape,
};
use rzn_tools_core::source_http::{fixture_problems, Recording, SourceHttp};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

macro_rules! conformance {
    ($feature:literal, $name:ident) => {
        #[cfg(feature = $feature)]
        #[tokio::test]
        async fn $name() {
            run(stringify!($name)).await;
        }
    };
}

conformance!("slack", slack);
conformance!("discord", discord);
// new-connector: conformance

fn fixtures(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures")
        .join(name)
}

struct Kit {
    name: String,
    dir: PathBuf,
}

impl Kit {
    fn connector(&self, scenario: &str) -> Box<dyn rzn_tools_core::Connector> {
        let recording = Recording::read(&self.dir.join(scenario)).unwrap_or_else(|e| panic!("{e}"));
        replay_connector(&self.name, SourceHttp::replay(recording))
            .unwrap_or_else(|| panic!("{} has no replay_connector line", self.name))
            .expect("replay connector")
    }

    async fn call(&self, scenario: &str, tool: &str, args: Value) -> Result<Value, String> {
        let connector = self.connector(scenario);
        self.call_on(connector.as_ref(), tool, args).await
    }

    async fn call_on(
        &self,
        connector: &dyn rzn_tools_core::Connector,
        tool: &str,
        args: Value,
    ) -> Result<Value, String> {
        let arguments: Map<String, Value> = args.as_object().cloned().unwrap_or_default();
        let result = connector
            .call_tool(CallToolRequestParam {
                name: tool.to_string().into(),
                arguments: Some(arguments),
            })
            .await
            .map_err(|e| e.to_string())?;
        result
            .structured_content
            .ok_or_else(|| format!("{tool} answered no structured content"))
    }

    /// Every page of a listing, through one connector (so its recording answers in order).
    async fn list_all(&self, scenario: &str, tool: &str, args: &Value) -> Vec<ItemsPage> {
        let connector = self.connector(scenario);
        let mut pages = Vec::new();
        let mut cursor: Option<String> = None;
        loop {
            let mut args = args.clone();
            if let Some(cursor) = &cursor {
                args["cursor"] = json!(cursor);
            }
            let value = self
                .call_on(connector.as_ref(), tool, args)
                .await
                .unwrap_or_else(|e| panic!("{scenario}: {tool}: {e}"));
            let page = items_page_from_value(value).unwrap_or_else(|e| panic!("{scenario}: {e}"));
            cursor = page.next_cursor.clone();
            pages.push(page);
            assert!(pages.len() < 1_000, "{scenario}: the listing never ends");
            if cursor.is_none() {
                return pages;
            }
        }
    }

    async fn get(&self, scenario: &str, keys: &[String]) -> ItemsBatch {
        let connector = self.connector(scenario);
        let mut batch = ItemsBatch::default();
        for key in keys {
            let value = self
                .call_on(connector.as_ref(), "get", json!({"item_ref": key}))
                .await
                .unwrap_or_else(|e| panic!("{scenario}: get {key}: {e}"));
            let answer = get_answer_from_value(value).unwrap_or_else(|e| panic!("{key}: {e}"));
            batch.items.extend(answer.items);
            batch.gone.extend(answer.gone);
            batch.failed.extend(answer.failed);
        }
        batch
    }
}

/// Entries by key; a key listed twice fails C2.
fn entries(scenario: &str, pages: &[ItemsPage]) -> BTreeMap<String, Item> {
    let mut out = BTreeMap::new();
    for item in pages.iter().flat_map(|page| page.items.iter()) {
        assert!(
            out.insert(item.key.clone(), item.clone()).is_none(),
            "C2 {scenario}: key {} is listed twice",
            item.key
        );
    }
    out
}

fn last_state(scenario: &str, pages: &[ItemsPage]) -> String {
    let last = pages.last().expect("a page");
    assert!(
        pages[..pages.len() - 1].iter().all(|p| p.state.is_none()),
        "C3 {scenario}: only the last page carries state"
    );
    last.state
        .clone()
        .unwrap_or_else(|| panic!("C3 {scenario}: the last page has no state"))
}

fn keys(value: &Value) -> BTreeSet<String> {
    value
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(str::to_string)
        .collect()
}

fn breadth(kind: PrincipalKind) -> u8 {
    match kind {
        PrincipalKind::User => 1,
        PrincipalKind::Group | PrincipalKind::SiteGroup => 2,
        PrincipalKind::EveryoneInternal => 3,
        PrincipalKind::Everyone => 4,
    }
}

/// How wide an item's readers are: 0 when unreadable.
fn widest(item: &Item) -> u8 {
    item.acl
        .as_ref()
        .map(|acl| {
            acl.principals
                .iter()
                .map(|p| breadth(p.kind))
                .max()
                .unwrap_or(0)
        })
        .unwrap_or(0)
}

/// C5: the shape's rules beyond `Item::check`.
fn check_shape(shape: Shape, item: &Item) -> Result<(), String> {
    item.check()?;
    match shape {
        Shape::Conversation | Shape::Record | Shape::MailThread => {
            if item.blocks.is_empty() {
                return Err("a conversation item has no blocks".into());
            }
            // A tree (a `comment` answers a `post`) opens with its post; a flat item may still
            // link some of its messages.
            let tree = item.blocks.iter().any(|b| b.kind == "comment");
            if tree && item.blocks[0].kind != "post" {
                return Err("a tree has no post root first".into());
            }
            for block in &item.blocks {
                if block.author.is_none() && item.author.is_none() {
                    return Err(format!("block {} has no author", block.id));
                }
            }
        }
        Shape::Transcript => {}
        Shape::Document => {
            if item
                .document
                .as_ref()
                .is_none_or(|d| d.media_type.is_empty())
            {
                return Err("a document has no media type".into());
            }
        }
    }
    Ok(())
}

fn golden_path(dir: &Path, key: &str) -> PathBuf {
    let name: String = key
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '.' {
                c
            } else {
                '_'
            }
        })
        .collect();
    dir.join("items").join(format!("{name}.json"))
}

async fn run(name: &str) {
    let kit = Kit {
        name: name.to_string(),
        dir: fixtures(name),
    };
    let scenario: Value = serde_json::from_str(
        &std::fs::read_to_string(kit.dir.join("scenario.json")).expect("scenario.json"),
    )
    .expect("scenario json");

    // C9 hygiene first: nothing else should run over a leaking fixture.
    let mut stack = vec![kit.dir.clone()];
    while let Some(dir) = stack.pop() {
        for entry in std::fs::read_dir(&dir).expect("fixture dir") {
            let path = entry.expect("entry").path();
            if path.is_dir() {
                stack.push(path);
            } else if let Ok(text) = std::fs::read_to_string(&path) {
                let problems = fixture_problems(&text);
                assert!(problems.is_empty(), "C9 {}: {problems:?}", path.display());
            }
        }
    }

    // C1 describe.
    let described = kit
        .call(
            &scenario["full"]["dir"].as_str().unwrap_or("full"),
            "describe",
            json!({}),
        )
        .await
        .expect("describe");
    let schema = jsonschema::JSONSchema::compile(&description_schema()).expect("schema");
    assert!(schema.is_valid(&described), "C1: describe fails its schema");
    let description: Description = serde_json::from_value(described).expect("C1 description");
    let mut kinds = BTreeMap::new();
    for kind in &description.kinds {
        let shape = kind
            .shape
            .unwrap_or_else(|| panic!("C1: kind {} declares no shape", kind.kind));
        assert!(
            kind.auth.is_some(),
            "C1: kind {} declares no auth",
            kind.kind
        );
        let acl = kind
            .acl
            .unwrap_or_else(|| panic!("C1: kind {} declares no acl", kind.kind));
        assert!(
            !kind.change_types.is_empty(),
            "C1: kind {} declares no change types",
            kind.kind
        );
        kinds.insert(kind.kind.clone(), (shape, acl));
    }

    // C2 paging.
    let full_dir = scenario["full"]["dir"].as_str().unwrap_or("full");
    let full_args = scenario["full"]["list_args"].clone();
    let full_pages = kit.list_all(full_dir, "list", &full_args).await;
    assert!(
        full_pages.len() >= 3,
        "C2: the full scenario must span 3 pages, has {}",
        full_pages.len()
    );
    let full = entries("full", &full_pages);
    let expected_full = keys(&scenario["full"]["keys"]);
    assert_eq!(
        full.keys().cloned().collect::<BTreeSet<_>>(),
        expected_full,
        "C2: full keys"
    );
    let since = last_state("full", &full_pages);

    // C7 (listing): every entry of an acl kind carries a readable or unreadable acl, never public.
    let acl_kinds = |item: &Item| {
        matches!(
            kinds.get(&item.kind),
            Some((_, AclScope::Item | AclScope::Container))
        )
    };
    for item in full.values().filter(|item| acl_kinds(item)) {
        let acl = item
            .acl
            .as_ref()
            .unwrap_or_else(|| panic!("C7: {} has no acl", item.key));
        acl.check()
            .unwrap_or_else(|e| panic!("C7: {}: {e}", item.key));
    }

    // C5 shape and C6 golden, over every key of the full listing.
    let batch = kit
        .get(full_dir, &full.keys().cloned().collect::<Vec<_>>())
        .await;
    assert!(
        batch.failed.is_empty() && batch.gone.is_empty(),
        "C5: full gets failed: {:?}",
        batch.failed
    );
    assert_eq!(batch.items.len(), full.len(), "C5: one item per key");
    let bless = std::env::var_os("RZN_BLESS").is_some();
    let item_schema = jsonschema::JSONSchema::compile(&item_schema()).expect("item schema");
    for item in &batch.items {
        let (shape, _) = kinds[&item.kind];
        check_shape(shape, item).unwrap_or_else(|e| panic!("C5 {}: {e}", item.key));
        let value = serde_json::to_value(item).expect("item json");
        assert!(
            item_schema.is_valid(&value),
            "C5 {}: fails the item schema",
            item.key
        );
        if acl_kinds(item) {
            assert!(item.acl.is_some(), "C7: got {} without an acl", item.key);
        }
        let path = golden_path(&kit.dir, &item.key);
        if bless {
            std::fs::create_dir_all(path.parent().expect("items dir")).expect("items dir");
            std::fs::write(
                &path,
                serde_json::to_string_pretty(&value).expect("json") + "\n",
            )
            .expect("bless");
        } else {
            let golden: Value = serde_json::from_str(
                &std::fs::read_to_string(&path)
                    .unwrap_or_else(|_| panic!("C6: no golden {}", path.display())),
            )
            .expect("golden json");
            assert_eq!(value, golden, "C6: {} drifted from its golden", item.key);
        }
    }

    // C3 delta: created, edited and removed against the full listing; the state moves on.
    let delta = &scenario["delta"];
    let delta_dir = delta["dir"].as_str().unwrap_or("delta");
    let mut delta_args = delta["list_args"].clone();
    delta_args["since"] = json!(since);
    let delta_pages = kit.list_all(delta_dir, "list", &delta_args).await;
    let changed = entries("delta", &delta_pages);
    let created: BTreeSet<String> = changed
        .keys()
        .filter(|k| !full.contains_key(*k))
        .cloned()
        .collect();
    let edited: BTreeSet<String> = changed
        .iter()
        .filter(|(k, item)| {
            full.get(*k)
                .is_some_and(|before| before.marker != item.marker)
        })
        .map(|(k, _)| k.clone())
        .collect();
    let removed: BTreeSet<String> = delta_pages
        .iter()
        .flat_map(|p| p.removed.iter().cloned())
        .collect();
    assert_eq!(created, keys(&delta["expect"]["created"]), "C3: created");
    assert_eq!(edited, keys(&delta["expect"]["edited"]), "C3: edited");
    assert_eq!(removed, keys(&delta["expect"]["removed"]), "C3: removed");
    assert!(
        delta_pages.iter().all(|p| p.mode.is_some()),
        "C3: a delta page says mode delta"
    );
    let next = last_state("delta", &delta_pages);
    assert_ne!(next, since, "C3: the state moves on");
    if let Some(reset) = delta.get("reset") {
        let mut args = delta["list_args"].clone();
        args["since"] = reset["since"].clone();
        let error = kit
            .call(reset["dir"].as_str().expect("reset dir"), "list", args)
            .await;
        assert!(
            error.is_err_and(|e| e.contains("reset")),
            "C3: an expired since is a reset error"
        );
    }

    // C4 deletes: a removed key answers gone, never an empty item.
    let gone = keys(&scenario["gone"]["keys"]);
    let batch = kit
        .get(
            scenario["gone"]["dir"].as_str().unwrap_or(delta_dir),
            &gone.iter().cloned().collect::<Vec<_>>(),
        )
        .await;
    assert_eq!(
        batch.gone.iter().cloned().collect::<BTreeSet<_>>(),
        gone,
        "C4: gone keys"
    );
    assert!(batch.items.is_empty(), "C4: a gone key answered an item");

    // C7 permissions: widening, narrowing and unreadable are readers-only changes.
    let acl = &scenario["acl"];
    let after_pages = kit
        .list_all(
            acl["after"].as_str().expect("acl after"),
            "list",
            &full_args,
        )
        .await;
    let after = entries("acl after", &after_pages);
    for (name, wider) in [("widened", true), ("narrowed", false)] {
        for key in keys(&acl[name]) {
            let (before, now) = (&full[&key], &after[&key]);
            assert_eq!(
                before.marker, now.marker,
                "C7 {key}: a permissions change is not a content change"
            );
            assert_eq!(
                widest(now) > widest(before),
                wider,
                "C7 {key} was not {name}"
            );
            assert_ne!(widest(now), widest(before), "C7 {key} was not {name}");
        }
    }
    for key in keys(&acl["unreadable"]) {
        let item = after
            .get(&key)
            .unwrap_or_else(|| panic!("C7: {key} not listed"));
        assert!(
            item.acl.as_ref().is_some_and(|a| a.unreadable.is_some()),
            "C7: {key} is not unreadable"
        );
    }
    assert!(
        after.values().chain(full.values()).all(|item| item
            .audience
            .is_none_or(|a| a != rzn_tools_core::item::Audience::Public)),
        "C7: a source never makes an item public"
    );

    // C7 group members: a member added widens, a member removed narrows, an ambiguous email is dropped.
    if let Some(principals) = scenario.get("principals") {
        let members =
            |pages: &[ItemsPage]| -> (BTreeSet<String>, BTreeMap<String, Option<String>>) {
                let group = principals["group"].as_str().expect("group key");
                let mut members = BTreeSet::new();
                let mut emails = BTreeMap::new();
                for item in pages.iter().flat_map(|p| p.items.iter()) {
                    if item.key == group {
                        members = keys(&item.fields["members"]);
                    } else if item.fields.get("principal_kind") == Some(&json!("user")) {
                        let id = item.fields["external_id"]
                            .as_str()
                            .expect("user id")
                            .to_string();
                        emails.insert(
                            id,
                            item.fields
                                .get("email")
                                .and_then(Value::as_str)
                                .map(str::to_string),
                        );
                    }
                }
                (members, emails)
            };
        let args = principals["list_args"].clone();
        let before = kit
            .list_all(
                principals["before"].as_str().expect("before"),
                "principals",
                &args,
            )
            .await;
        let after = kit
            .list_all(
                principals["after"].as_str().expect("after"),
                "principals",
                &args,
            )
            .await;
        let ((was, _), (now, emails)) = (members(&before), members(&after));
        assert_eq!(
            now.difference(&was).cloned().collect::<BTreeSet<_>>(),
            keys(&principals["added"]),
            "C7: added members"
        );
        assert_eq!(
            was.difference(&now).cloned().collect::<BTreeSet<_>>(),
            keys(&principals["dropped"]),
            "C7: dropped members"
        );
        for id in keys(&principals["no_email"]) {
            assert_eq!(
                emails.get(&id),
                Some(&None),
                "C7: {id} keeps an ambiguous or missing email"
            );
        }
    }

    // C8 rate: a 429 beyond the honoured wait is rate_limited with retry_after_s.
    let rate = &scenario["rate"];
    let key = rate["get"].as_str().expect("rate key").to_string();
    let batch = kit
        .get(rate["dir"].as_str().unwrap_or("rate"), &[key.clone()])
        .await;
    let failure = batch
        .failed
        .get(&key)
        .unwrap_or_else(|| panic!("C8: {key} did not fail"));
    assert_eq!(failure.class, GetErrorClass::RateLimited, "C8: class");
    assert_eq!(
        failure.retry_after_s,
        rate["retry_after_s"].as_u64(),
        "C8: retry_after_s"
    );
}
