//! The connector kit's conformance checks (backend `docs/plans/source-network/connector-kit-spec.md`
//! section 6). A connector adds `conformance!(<feature>, <name>);` below, its recorded fixtures under
//! `tests/fixtures/<name>/` and a `scenario.json` naming its calls and expectations. Replay needs no
//! network and no credentials. `RZN_BLESS=1` rewrites the golden items (`items/`).
//!
//! C1 describe · C2 paging · C3 delta · C4 deletes · C5 shape · C6 golden · C7 permissions
//! (widening, narrowing, unreadable, group members) · C8 rate · C9 fixture hygiene.
//!
//! A family that has a `describe` tool but is not a kit connector (it does not read through
//! `SourceHttp`, so it has no replay) adds `described!(<feature>, <name>, <constructor>);`. It
//! runs the checks that need no network on the real connector and on its item fixtures
//! (`tests/fixtures/items/<name>_*.json`): C1, C2 (page rules), C5, C6, C7 and C9, and asserts
//! that C3 and C4 do not apply (no delta declared). `every_described_family_is_registered` fails
//! when a connector gains a `describe` tool without a line here.
//!
//! `installed_cli_describe_matches_this_build` (ignored unless asked for) checks an installed
//! binary against this build:
//! `RZN_CLI_BIN=$(command -v rzn-tools) make test CARGO_ARGS="-p rzn_tools_core --features
//! youtube,hackernews,rss --test connector_conformance -- --ignored"`.
#![allow(dead_code, unused_imports, unused_macros)]

use rmcp::model::CallToolRequestParam;
use rzn_tools_core::connectors::replay_connector;
use rzn_tools_core::item::{
    description_schema, get_answer_from_value, item_schema, items_page_from_value, AclScope,
    Description, GetErrorClass, Item, ItemsBatch, ItemsPage, KindDescription, PrincipalKind, Shape,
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

macro_rules! described {
    ($feature:literal, $name:ident, $connector:expr) => {
        #[cfg(feature = $feature)]
        #[tokio::test]
        async fn $name() {
            let connector: Box<dyn rzn_tools_core::Connector> = Box::new($connector);
            run_described(stringify!($name), connector.as_ref()).await;
        }
    };
}

described!(
    "youtube",
    youtube,
    rzn_tools_core::connectors::youtube::YouTubeConnector::new(None)
        .await
        .expect("youtube connector")
);
described!(
    "hackernews",
    hackernews,
    rzn_tools_core::connectors::hackernews::HackerNewsConnector::new().expect("hn connector")
);
described!(
    "rss",
    rss,
    rzn_tools_core::connectors::rss::RssConnector::new(rzn_tools_core::auth::AuthDetails::new())
        .await
        .expect("rss connector")
);
described!(
    "web",
    web,
    rzn_tools_core::connectors::web::WebConnector::new(rzn_tools_core::auth::AuthDetails::new())
        .await
        .expect("web connector")
);
described!(
    "localfs",
    localfs,
    rzn_tools_core::connectors::localfs::LocalFsConnector::new()
);

/// Every family with a `describe` tool, kit or not. A connector's directory name is its name.
const REGISTERED: &[&str] = &[
    "discord",
    "hackernews",
    "localfs",
    "rss",
    "slack",
    "web",
    "youtube",
    // new-connector: registered
];

/// Fixtures the described checks do not read yet, and why.
const KNOWN_FIXTURE_GAPS: &[(&str, &str)] = &[(
    "web_scrape_url.json",
    "a scrape with blocks from before web described its pages as documents; C5 refuses it",
)];

/// The families compiled into this test run, for the installed-binary check.
fn compiled_families() -> Vec<&'static str> {
    let mut names = Vec::new();
    #[cfg(feature = "youtube")]
    names.push("youtube");
    #[cfg(feature = "hackernews")]
    names.push("hackernews");
    #[cfg(feature = "rss")]
    names.push("rss");
    #[cfg(feature = "web")]
    names.push("web");
    #[cfg(feature = "localfs")]
    names.push("localfs");
    names
}

/// A1 of the release proof: a connector that answers `describe` is run by this file.
#[test]
fn every_described_family_is_registered() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("src/connectors");
    let mut described = BTreeSet::new();
    for entry in std::fs::read_dir(&root).expect("connectors directory") {
        let dir = entry.expect("entry").path();
        if !dir.is_dir() {
            continue;
        }
        let name = dir.file_name().unwrap().to_string_lossy().to_string();
        let mut stack = vec![dir];
        while let Some(dir) = stack.pop() {
            for entry in std::fs::read_dir(&dir).expect("connector directory") {
                let path = entry.expect("entry").path();
                if path.is_dir() {
                    stack.push(path);
                } else if std::fs::read_to_string(&path)
                    .is_ok_and(|text| text.contains("\"describe\" =>"))
                {
                    described.insert(name.clone());
                }
            }
        }
    }
    let registered: BTreeSet<String> = REGISTERED.iter().map(|name| name.to_string()).collect();
    assert_eq!(
        described, registered,
        "a connector with a describe tool needs a conformance! or described! line"
    );
    let this_file = std::fs::read_to_string(
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/connector_conformance.rs"),
    )
    .expect("this file");
    for name in REGISTERED {
        assert!(
            this_file.contains(&format!("\", {name})"))
                || this_file.contains(&format!("\",\n    {name},")),
            "{name} is listed but has no conformance run"
        );
    }
}

/// `make new-connector` writes next to marker lines. Losing one breaks it, so it fails here.
#[test]
fn the_scaffold_finds_its_places() {
    let core = Path::new(env!("CARGO_MANIFEST_DIR"));
    let script = std::fs::read_to_string(core.join("../scripts/new_connector.sh")).expect("script");
    let places = ["tests/connector_conformance.rs", "src/connectors/mod.rs"]
        .map(|file| std::fs::read_to_string(core.join(file)).expect("a file the script edits"));
    let mut markers = 0;
    for line in script.lines().filter(|line| line.starts_with("edit(")) {
        let Some(marker) = line
            .split('"')
            .find(|part| part.trim_start().starts_with("// new-connector: "))
        else {
            continue;
        };
        let marker = marker.trim_end_matches("\\n");
        markers += 1;
        assert!(
            places
                .iter()
                .any(|text| text.lines().any(|line| line == marker)),
            "scripts/new_connector.sh looks for {marker:?}, which no file has"
        );
    }
    assert!(markers >= 3, "found only {markers} markers in the script");
}

/// C1: every kind says how long its listing marker may be trusted, and one with deltas how long
/// they may be trusted alone.
fn check_intervals(name: &str, kind: &KindDescription) {
    assert!(
        kind.recheck_interval_s.is_some_and(|seconds| seconds > 0),
        "C1 {name}: kind {} declares no recheck interval",
        kind.kind
    );
    assert!(
        !kind
            .delta
            .is_some_and(|delta| delta.full_list_interval_s.unwrap_or(0) == 0),
        "C1 {name}: kind {} declares deltas but no full-list interval",
        kind.kind
    );
}

async fn describe_of(connector: &dyn rzn_tools_core::Connector) -> Value {
    connector
        .call_tool(CallToolRequestParam {
            name: "describe".to_string().into(),
            arguments: Some(Map::new()),
        })
        .await
        .expect("describe answers")
        .structured_content
        .expect("describe answers structured content")
}

/// The checks a described family passes without a network: the real connector's describe and
/// tool list, and its committed item fixtures.
async fn run_described(name: &str, connector: &dyn rzn_tools_core::Connector) {
    // C1 describe: valid, complete, and bound to tools that exist and speak item_v2.
    let described = describe_of(connector).await;
    let schema = jsonschema::JSONSchema::compile(&description_schema()).expect("describe schema");
    assert!(
        schema.is_valid(&described),
        "C1 {name}: describe fails its schema"
    );
    let description: Description = serde_json::from_value(described).expect("C1 description");
    assert_eq!(
        description.connector, name,
        "C1: the connector names itself"
    );
    assert!(!description.kinds.is_empty(), "C1 {name}: no kinds");
    let tools = connector.list_tools(None).await.expect("list_tools").tools;
    let tool = |wanted: &str| {
        tools
            .iter()
            .find(|tool| tool.name == wanted)
            .unwrap_or_else(|| panic!("C1 {name}: describe names {wanted}, which is not a tool"))
    };
    tool("describe");
    for kind in &description.kinds {
        assert!(
            kind.shape.is_some(),
            "C1 {name}: kind {} declares no shape",
            kind.kind
        );
        assert!(
            kind.auth.is_some(),
            "C1 {name}: kind {} declares no auth",
            kind.kind
        );
        assert!(
            kind.acl.is_some(),
            "C1 {name}: kind {} declares no acl",
            kind.kind
        );
        assert!(
            !kind.change_types.is_empty(),
            "C1 {name}: kind {} declares no change types",
            kind.kind
        );
        assert!(kind.get_batch_max >= 1, "C1 {name}: get_batch_max");
        check_intervals(name, kind);
        for bound in [&kind.list_tool, &kind.get_tool] {
            let schema = serde_json::to_string(&*tool(bound).input_schema).unwrap();
            assert!(
                schema.contains("item_v2")
                    || matches!(bound.as_str(), "list" | "get" | "get_entry"),
                "C1 {name}: {bound} takes no item_v2 output"
            );
        }
        // C3 and C4 are the delta checks: they apply to a kit connector only.
        assert!(
            kind.delta.is_none(),
            "C3 {name}: a kind that declares delta needs the kit's replay scenarios"
        );
    }
    let kind_of = |item: &Item| {
        description
            .kinds
            .iter()
            .find(|kind| kind.kind == item.kind)
            .unwrap_or_else(|| {
                panic!(
                    "C5 {name}: {} is of undescribed kind {}",
                    item.key, item.kind
                )
            })
    };
    let check_item = |item: &Item, full: bool| {
        let kind = kind_of(item);
        // The key follows the described identity rule up to its first placeholder.
        let prefix = kind.identity.split('<').next().unwrap_or_default();
        assert!(
            item.key.starts_with(prefix),
            "C5 {name}: key {} does not follow {}",
            item.key,
            kind.identity
        );
        if full {
            check_shape(kind.shape.expect("shape"), item)
                .unwrap_or_else(|e| panic!("C5 {name} {}: {e}", item.key));
        } else {
            item.check_listed()
                .unwrap_or_else(|e| panic!("C2 {name} {}: {e}", item.key));
        }
        // C7: a kind with no acl delivers no acl.
        if kind.acl == Some(AclScope::None) {
            assert!(item.acl.is_none(), "C7 {name}: {} carries an acl", item.key);
        }
    };

    let item_schema = jsonschema::JSONSchema::compile(&item_schema()).expect("item schema");
    let dir = fixtures("items");
    let mut checked = 0;
    for entry in std::fs::read_dir(&dir).expect("item fixtures") {
        let path = entry.expect("entry").path();
        let file = path.file_name().unwrap().to_string_lossy().to_string();
        if !file.starts_with(&format!("{name}_")) || !file.ends_with(".json") {
            continue;
        }
        if KNOWN_FIXTURE_GAPS.iter().any(|(gap, _)| *gap == file) {
            continue;
        }
        let text = std::fs::read_to_string(&path).expect("fixture");
        // C9 hygiene.
        let problems = fixture_problems(&text);
        assert!(problems.is_empty(), "C9 {}: {problems:?}", path.display());
        let value: Value = serde_json::from_str(&text).expect("fixture json");
        if value["type"] == "rzn.items/v2" {
            // C2: the page rules, and no key twice.
            let page = items_page_from_value(value.clone())
                .unwrap_or_else(|e| panic!("C2 {name} {file}: {e}"));
            entries(&file, std::slice::from_ref(&page));
            for item in &page.items {
                // A listing may hand over whole items (rss) or entries for get to fill.
                check_item(item, !item.blocks.is_empty() || item.document.is_some());
            }
        } else {
            // C5 shape and C6 golden: the fixture is a full item and reads back unchanged.
            let batch = get_answer_from_value(value.clone())
                .unwrap_or_else(|e| panic!("C5 {name} {file}: {e}"));
            assert!(
                batch.failed.is_empty(),
                "C5 {name} {file}: {:?}",
                batch.failed
            );
            assert_eq!(batch.items.len(), 1, "C5 {name} {file}: one item");
            let item = &batch.items[0];
            check_item(item, true);
            assert!(
                item_schema.is_valid(&value),
                "C5 {name} {file}: fails the item schema"
            );
            assert_eq!(
                serde_json::to_value(item).unwrap(),
                value,
                "C6 {name} {file}: the item drifted from its fixture"
            );
        }
        checked += 1;
    }
    if matches!(name, "youtube" | "hackernews" | "rss") {
        assert!(
            checked >= 1,
            "{name}: no item fixture under tests/fixtures/items"
        );
    }
}

/// The installed binary answers `describe` exactly as this build's library does, for every
/// described family compiled in. A binary that predates a family's describe fails here.
#[tokio::test]
#[ignore = "needs RZN_CLI_BIN, the path of the binary to check"]
async fn installed_cli_describe_matches_this_build() {
    let binary = std::env::var("RZN_CLI_BIN").expect("set RZN_CLI_BIN to the binary to check");
    let families = compiled_families();
    assert!(
        ["youtube", "hackernews", "rss"]
            .iter()
            .all(|name| families.contains(name)),
        "run with --features youtube,hackernews,rss; compiled: {families:?}"
    );
    let registry = rzn_tools_core::build_registry_enabled_only().await;
    for name in families {
        let connector = registry
            .get_provider(name)
            .unwrap_or_else(|| panic!("{name} is not in this build's registry"));
        let library = describe_of(connector.lock().await.as_ref()).await;
        let output = std::process::Command::new(&binary)
            .args(["call", name, "describe", "--args", "{}", "--output", "json"])
            .output()
            .unwrap_or_else(|e| panic!("{binary}: {e}"));
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success(),
            "{binary} call {name} describe failed: {}{}",
            stdout,
            String::from_utf8_lossy(&output.stderr)
        );
        let answer: Value = serde_json::from_str(&stdout)
            .unwrap_or_else(|e| panic!("{name}: the binary printed no JSON ({e}): {stdout}"));
        assert_eq!(
            answer["data"]["result"], library,
            "{name}: the installed describe differs from this build"
        );
        println!("{name}: installed describe matches this build");
    }
}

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
                .map_or(true, |d| d.media_type.is_empty())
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
        check_intervals(name, kind);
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
            .map_or(true, |a| a != rzn_tools_core::item::Audience::Public)),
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
