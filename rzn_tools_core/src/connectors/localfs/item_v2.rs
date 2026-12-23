//! A folder in `rzn.item/v2`: one item per file, a document the index reads like an uploaded file.
//!
//! Identity is the file's path below the folder the owner added ([`item_key`]), the same string on
//! every operating system and as an object key under a bucket prefix. The folder's own location
//! is the `path` argument the host passes on every call; it is never part of a key, url or hash.
//! The version of an item is the SHA-256 of the file's bytes (`document.sha256`); a listing carries
//! only a cheap marker (`size:mtime`) so an unchanged folder is not read again.
//!
//! Skip rules follow `list_files`: hidden files are listed, symlinks are followed, a broken
//! symlink or a non-regular file is not an item. A name that is not UTF-8 is skipped. A directory
//! that cannot be read fails the listing, because a Full listing treats a missing key as deleted.

use super::{detect_file_type, expand_path, FileType};
use crate::error::ConnectorError;
use crate::ingest;
use crate::item::{
    shared_item_fields, AclScope, AuthHint, AuthKind, ChangeType, Description, DocumentRef,
    FieldDescription, FieldType, GetError, GetErrorClass, Item, ItemsBatch, ItemsPage,
    KindDescription, Listing, Party, Shape, DAY_S,
};
use base64::{engine::general_purpose::STANDARD, Engine as _};
use rmcp::model::Tool;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use std::borrow::Cow;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};
use unicode_normalization::UnicodeNormalization;

const KIND: &str = "file";
const DEFAULT_LIMIT: usize = 200;
const MAX_LIMIT: usize = 1000;

/// The key of a file from its path below the folder: `/` separators, Unicode NFC, case kept, no
/// drive letter, no leading slash, no `.` segments. `None` for a path that leaves the folder
/// (`..`) or names nothing.
pub(super) fn item_key(relative: &str) -> Option<String> {
    let path = relative.replace('\\', "/");
    let bytes = path.as_bytes();
    let path = if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        &path[2..]
    } else {
        &path[..]
    };
    let mut segments = Vec::new();
    for segment in path.split('/') {
        match segment {
            "" | "." => {}
            ".." => return None,
            other => segments.push(other),
        }
    }
    if segments.is_empty() {
        return None;
    }
    Some(segments.join("/").nfc().collect())
}

fn media_type(path: &Path) -> &'static str {
    match detect_file_type(path) {
        FileType::Pdf => "application/pdf",
        FileType::Epub => "application/epub+zip",
        FileType::Docx => "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
        FileType::Html => "text/html",
        FileType::Markdown => "text/markdown",
        FileType::Code | FileType::Text => "text/plain",
        FileType::Unknown => "application/octet-stream",
    }
}

fn mtime_nanos(modified: Option<SystemTime>) -> u128 {
    modified
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_nanos())
}

/// What a listing entry and a full item share. Nothing here depends on the machine, so a copy of
/// the folder gives the same head (the date is the file's own modified time and is not part of the
/// index's fingerprint of a document).
fn head(key: &str, len: u64, modified: Option<SystemTime>) -> Item {
    let name = key.rsplit('/').next().unwrap_or(key);
    let url = key
        .split('/')
        .map(|segment| urlencoding::encode(segment).into_owned())
        .collect::<Vec<_>>()
        .join("/");
    let place = Party::named("Local files").with_id("localfs");
    let mut fields = json!({ "size_bytes": len });
    if let Some(extension) = Path::new(name).extension().and_then(|e| e.to_str()) {
        fields["extension"] = json!(extension.to_lowercase());
    }
    Item::new(key, KIND, format!("localfs:///{url}"))
        .with_title(name)
        .with_author(place.clone())
        .with_published_in(place)
        .with_published_at(modified.map(|t| chrono::DateTime::<chrono::Utc>::from(t).to_rfc3339()))
        .with_fields(fields)
}

#[derive(Serialize, Deserialize)]
struct ListCursor {
    after: String,
}

/// Every regular file below `dir` as (key, path). Fails on an unreadable directory, and on two
/// files with one key (names that differ only in Unicode form), rather than hiding either.
fn collect(root: &Path, dir: &Path, out: &mut Vec<(String, PathBuf)>) -> std::io::Result<()> {
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        let is_link = entry.file_type()?.is_symlink();
        let kind = if is_link {
            match std::fs::metadata(&path) {
                Ok(meta) => meta.file_type(),
                Err(_) => continue,
            }
        } else {
            entry.file_type()?
        };
        if kind.is_dir() {
            collect(root, &path, out)?;
        } else if kind.is_file() {
            let key = path
                .strip_prefix(root)
                .ok()
                .and_then(Path::to_str)
                .and_then(item_key);
            if let Some(key) = key {
                out.push((key, path));
            }
        }
    }
    Ok(())
}

/// One page of the folder, keys in ascending order, resuming after the cursor's key.
pub(super) fn list_page(
    root: &Path,
    cursor: Option<&str>,
    limit: usize,
) -> Result<ItemsPage, ConnectorError> {
    if !root.is_dir() {
        return Err(ConnectorError::InvalidParams(format!(
            "path is not a directory: {}",
            root.display()
        )));
    }
    let after = match cursor {
        Some(text) => Some(
            ingest::decode_cursor::<ListCursor>(text)
                .ok_or_else(|| ConnectorError::InvalidParams("Invalid cursor".to_string()))?
                .after,
        ),
        None => None,
    };
    let mut files = Vec::new();
    collect(root, root, &mut files)
        .map_err(|e| ConnectorError::Other(format!("Failed to read directory: {e}")))?;
    files.sort_by(|a, b| a.0.cmp(&b.0));
    if let Some(pair) = files.windows(2).find(|pair| pair[0].0 == pair[1].0) {
        return Err(ConnectorError::Other(format!(
            "two files have the key {}",
            pair[0].0
        )));
    }
    let start = after.map_or(0, |after| files.partition_point(|(key, _)| *key <= after));
    let rest = &files[start.min(files.len())..];
    let mut items = Vec::new();
    for (key, path) in rest.iter().take(limit) {
        // A file that vanished since the walk is left out of this page; the next listing omits it.
        let Ok(meta) = std::fs::metadata(path) else {
            continue;
        };
        let modified = meta.modified().ok();
        items.push(head(key, meta.len(), modified).with_marker(Some(format!(
            "{}:{}",
            meta.len(),
            mtime_nanos(modified)
        ))));
    }
    let next = match rest.get(limit.saturating_sub(1)) {
        Some((last, _)) if rest.len() > limit => Some(ingest::encode_cursor(&ListCursor {
            after: last.clone(),
        })?),
        _ => None,
    };
    Ok(ItemsPage::new(items, next, Listing::Full))
}

/// Reads a file once, hashing as it goes. `keep` also returns the bytes.
fn read_hashed(path: &Path, keep: bool) -> std::io::Result<(String, u64, Option<Vec<u8>>)> {
    let mut file = std::fs::File::open(path)?;
    let mut hasher = Sha256::new();
    let mut bytes = keep.then(Vec::new);
    let mut buffer = vec![0u8; 64 * 1024];
    let mut len = 0u64;
    loop {
        let n = file.read(&mut buffer)?;
        if n == 0 {
            break;
        }
        hasher.update(&buffer[..n]);
        len += n as u64;
        if let Some(bytes) = bytes.as_mut() {
            bytes.extend_from_slice(&buffer[..n]);
        }
    }
    Ok((format!("{:x}", hasher.finalize()), len, bytes))
}

/// The file a key names. A segment is matched as written, then by its NFC form, because a Linux
/// folder can hold names in another Unicode form than the key.
fn resolve(root: &Path, key: &str) -> std::io::Result<PathBuf> {
    let mut path = root.to_path_buf();
    for segment in key.split('/') {
        let direct = path.join(segment);
        if direct.symlink_metadata().is_ok() {
            path = direct;
            continue;
        }
        let found = std::fs::read_dir(&path)?
            .filter_map(Result::ok)
            .find(|entry| {
                entry
                    .file_name()
                    .to_str()
                    .is_some_and(|name| name.nfc().collect::<String>() == segment)
            });
        path = found
            .ok_or_else(|| std::io::Error::from(std::io::ErrorKind::NotFound))?
            .path();
    }
    Ok(path)
}

fn failure(class: GetErrorClass, code: &str, message: String) -> GetError {
    GetError {
        class,
        retry_after_s: None,
        code: Some(code.to_string()),
        message: Some(message),
    }
}

/// The answer for one key: the full item, `gone` when the file is not there, or a typed failure.
/// `include_content: false` hashes the file without keeping its bytes.
pub(super) fn get_one(root: &Path, key: &str, include_content: bool) -> ItemsBatch {
    let mut batch = ItemsBatch::default();
    if item_key(key).as_deref() != Some(key) {
        batch.failed.insert(
            key.to_string(),
            failure(
                GetErrorClass::Permanent,
                "invalid_key",
                "not a folder key".into(),
            ),
        );
        return batch;
    }
    let read = resolve(root, key).and_then(|path| {
        let meta = std::fs::metadata(&path)?;
        if !meta.is_file() {
            return Err(std::io::Error::from(std::io::ErrorKind::NotFound));
        }
        let (sha256, len, bytes) = read_hashed(&path, include_content)?;
        Ok((path, meta.modified().ok(), sha256, len, bytes))
    });
    match read {
        Ok((path, modified, sha256, len, bytes)) => {
            let mut item = head(key, len, modified);
            item.document = Some(DocumentRef {
                uri: key.to_string(),
                media_type: media_type(&path).to_string(),
                sha256: Some(sha256),
                content_base64: bytes.map(|bytes| STANDARD.encode(bytes)),
                ..DocumentRef::default()
            });
            batch.items.push(item);
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => batch.gone.push(key.to_string()),
        Err(e) => {
            let (class, code) = if e.kind() == std::io::ErrorKind::PermissionDenied {
                (GetErrorClass::Permanent, "unreadable")
            } else {
                (GetErrorClass::Transient, "io")
            };
            batch
                .failed
                .insert(key.to_string(), failure(class, code, e.to_string()));
        }
    }
    batch
}

pub(super) fn description() -> Description {
    let mut fields = shared_item_fields();
    fields.extend([
        FieldDescription::item("extension", FieldType::String),
        FieldDescription::item("size_bytes", FieldType::Number),
    ]);
    Description::new(
        "localfs",
        vec![KindDescription {
            kind: KIND.to_string(),
            identity: "<path below the folder: / separators, Unicode NFC, case kept>".to_string(),
            listing: Listing::Full,
            change_types: ChangeType::all(),
            get_batch_max: 1,
            scopes: vec!["path".to_string()],
            list_tool: "list".to_string(),
            get_tool: "get".to_string(),
            fields,
            shape: Some(Shape::Document),
            auth: Some(AuthHint {
                kind: AuthKind::Public,
                provider: None,
                scopes: Vec::new(),
            }),
            delta: None,
            // The marker is `size:mtime`: it misses only a rewrite that keeps both, as a sync or
            // archive tool that restores times can. The recheck hashes the whole folder.
            recheck_interval_s: Some(30 * DAY_S),
            rate: None,
            acl: Some(AclScope::None),
        }],
    )
}

fn path_arg(args: &Map<String, Value>) -> Result<PathBuf, ConnectorError> {
    args.get("path")
        .and_then(Value::as_str)
        .map(expand_path)
        .ok_or_else(|| ConnectorError::InvalidParams("Missing 'path' parameter".to_string()))
}

pub(super) async fn list(args: &Map<String, Value>) -> Result<ItemsPage, ConnectorError> {
    let root = path_arg(args)?;
    let cursor = args
        .get("cursor")
        .and_then(Value::as_str)
        .map(str::to_string);
    let limit = args
        .get("limit")
        .and_then(Value::as_u64)
        .map_or(DEFAULT_LIMIT, |n| (n as usize).clamp(1, MAX_LIMIT));
    tokio::task::spawn_blocking(move || list_page(&root, cursor.as_deref(), limit))
        .await
        .map_err(|e| ConnectorError::Other(e.to_string()))?
}

pub(super) async fn get(args: &Map<String, Value>) -> Result<ItemsBatch, ConnectorError> {
    let root = path_arg(args)?;
    let key = args
        .get("item_ref")
        .and_then(Value::as_str)
        .ok_or_else(|| ConnectorError::InvalidParams("get takes one item_ref".to_string()))?
        .to_string();
    let include_content = args
        .get("include_content")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    tokio::task::spawn_blocking(move || get_one(&root, &key, include_content))
        .await
        .map_err(|e| ConnectorError::Other(e.to_string()))
}

fn tool(name: &'static str, description: &'static str, schema: Value) -> Tool {
    Tool {
        name: Cow::Borrowed(name),
        title: None,
        description: Some(Cow::Borrowed(description)),
        input_schema: Arc::new(schema.as_object().cloned().unwrap_or_default()),
        output_schema: None,
        annotations: None,
        icons: None,
    }
}

pub(super) fn tools() -> Vec<Tool> {
    let meta = |category: &str| json!({"category": category, "supports_output_format": false});
    vec![
        tool(
            "describe",
            "What this connector gives an index: one `file` kind, keyed by path below the folder. Returns rzn.describe/v2.",
            json!({"type": "object", "properties": {}, "_meta": meta("describe")}),
        ),
        tool(
            "list",
            "One page of every file below a folder as rzn.items/v2 entries, keys ascending (listing is full: a key missing from a finished listing was deleted). Page with cursor.",
            json!({"type": "object", "properties": {
                "path": {"type": "string", "description": "The folder the owner added"},
                "cursor": {"type": "string"},
                "limit": {"type": "integer", "default": DEFAULT_LIMIT, "maximum": MAX_LIMIT}
            }, "required": ["path"], "_meta": meta("list")}),
        ),
        tool(
            "get",
            "One file by key (item_ref) as a document item: its bytes (base64) and their SHA-256 as document.sha256. Answers items, gone or a typed failure.",
            json!({"type": "object", "properties": {
                "path": {"type": "string", "description": "The folder the owner added"},
                "item_ref": {"type": "string", "description": "Key from list: path below the folder"},
                "include_content": {"type": "boolean", "default": true, "description": "false: hash the file without returning its bytes"}
            }, "required": ["path", "item_ref"], "_meta": meta("get")}),
        ),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::item::get_answer_from_value;
    use crate::Connector;
    use rmcp::model::CallToolRequestParam;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct Dir(PathBuf);

    impl Dir {
        fn new() -> Self {
            static N: AtomicUsize = AtomicUsize::new(0);
            let path = std::env::temp_dir().join(format!(
                "rzn-localfs-{}-{}",
                std::process::id(),
                N.fetch_add(1, Ordering::SeqCst)
            ));
            std::fs::create_dir_all(&path).unwrap();
            Dir(path)
        }

        fn write(&self, relative: &str, bytes: &[u8]) {
            let path = self.0.join(relative);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, bytes).unwrap();
        }
    }

    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn all_keys(root: &Path, limit: usize) -> (Vec<String>, usize) {
        let (mut keys, mut pages, mut cursor) = (Vec::new(), 0, None::<String>);
        loop {
            let page = list_page(root, cursor.as_deref(), limit).unwrap();
            assert_eq!(page.listing, Listing::Full);
            pages += 1;
            keys.extend(page.items.iter().map(|item| item.key.clone()));
            match page.next_cursor {
                Some(next) => cursor = Some(next),
                None => return (keys, pages),
            }
        }
    }

    #[test]
    fn keys_are_one_string_on_every_system() {
        assert_eq!(
            item_key("Books/Fiction/Dune.epub").unwrap(),
            "Books/Fiction/Dune.epub"
        );
        assert_eq!(
            item_key(r"Books\Fiction\Dune.epub").unwrap(),
            "Books/Fiction/Dune.epub"
        );
        assert_eq!(
            item_key(r"C:\Books\Fiction\Dune.epub").unwrap(),
            "Books/Fiction/Dune.epub"
        );
        assert_eq!(
            item_key("/Books/./Fiction//Dune.epub").unwrap(),
            "Books/Fiction/Dune.epub"
        );
        // "e" + combining acute (NFD) and the single code point (NFC) are one key; case is kept.
        assert_eq!(
            item_key("Caf\u{65}\u{301}/Re\u{301}sume\u{301}.PDF").unwrap(),
            "Caf\u{e9}/R\u{e9}sum\u{e9}.PDF"
        );
        assert!(item_key("../secret").is_none());
        assert!(item_key("a/../../b").is_none());
        assert!(item_key("").is_none());
        assert!(item_key(r"C:\").is_none());
    }

    #[test]
    fn a_folder_lists_full_in_stable_pages_without_its_location() {
        let dir = Dir::new();
        for name in [
            "b.md",
            "a.md",
            "Books/Fiction/Dune.epub",
            "Books/z.txt",
            ".hidden",
            "c.md",
        ] {
            dir.write(name, name.as_bytes());
        }
        let (keys, pages) = all_keys(&dir.0, 2);
        let mut sorted = keys.clone();
        sorted.sort();
        assert_eq!(keys, sorted);
        assert_eq!(
            keys,
            [
                ".hidden",
                "Books/Fiction/Dune.epub",
                "Books/z.txt",
                "a.md",
                "b.md",
                "c.md"
            ]
        );
        assert_eq!(pages, 3);
        assert_eq!(all_keys(&dir.0, 100), (keys, 1));
        let page = list_page(&dir.0, None, 100).unwrap();
        let json = serde_json::to_string(&page).unwrap();
        assert!(!json.contains(dir.0.to_str().unwrap()));
        assert!(page
            .items
            .iter()
            .all(|item| item.check_listed().is_ok() && item.marker.is_some()));
    }

    #[test]
    fn get_returns_the_bytes_and_their_hash_the_same_in_a_copy() {
        let dir = Dir::new();
        // Bigger than the read buffer, so the hash runs over several chunks.
        let bytes: Vec<u8> = (0..200_000u32).map(|n| (n % 251) as u8).collect();
        dir.write("Books/Dune.epub", &bytes);
        let copy = Dir::new();
        copy.write("Books/Dune.epub", &bytes);

        let batch = get_one(&dir.0, "Books/Dune.epub", true);
        let item = batch.items[0].clone();
        item.check().unwrap();
        let document = item.document.as_ref().unwrap();
        assert_eq!(document.media_type, "application/epub+zip");
        assert_eq!(
            document.sha256.as_deref(),
            Some(format!("{:x}", Sha256::digest(&bytes)).as_str())
        );
        assert_eq!(
            STANDARD
                .decode(document.content_base64.as_ref().unwrap())
                .unwrap(),
            bytes
        );
        assert!(item.marker.is_none());

        let mut other = get_one(&copy.0, "Books/Dune.epub", true).items.remove(0);
        let mut mine = item.clone();
        other.published_at = None;
        mine.published_at = None;
        assert_eq!(mine, other);

        let streamed = get_one(&dir.0, "Books/Dune.epub", false).items.remove(0);
        let streamed = streamed.document.unwrap();
        assert!(streamed.content_base64.is_none());
        assert_eq!(streamed.sha256, document.sha256);

        let json = serde_json::to_value(&batch).unwrap();
        assert_eq!(get_answer_from_value(json).unwrap().items.len(), 1);
    }

    #[test]
    fn a_changed_file_changes_the_version_and_a_deleted_one_disappears() {
        let dir = Dir::new();
        dir.write("a.txt", b"one");
        dir.write("b.txt", b"two");
        let first = get_one(&dir.0, "a.txt", false).items[0]
            .document
            .clone()
            .unwrap()
            .sha256;
        dir.write("a.txt", b"one!");
        let second = get_one(&dir.0, "a.txt", false).items[0]
            .document
            .clone()
            .unwrap()
            .sha256;
        assert_ne!(first, second);

        std::fs::remove_file(dir.0.join("b.txt")).unwrap();
        assert_eq!(all_keys(&dir.0, 10).0, ["a.txt"]);
        assert_eq!(get_one(&dir.0, "b.txt", true).gone, ["b.txt"]);
        assert!(!get_one(&dir.0, "../a.txt", true).failed.is_empty());
    }

    #[test]
    fn a_decomposed_name_on_disk_is_listed_and_fetched_by_its_nfc_key() {
        let dir = Dir::new();
        dir.write("Re\u{301}sume\u{301}.txt", b"cv");
        let (keys, _) = all_keys(&dir.0, 10);
        assert_eq!(keys, ["R\u{e9}sum\u{e9}.txt"]);
        assert_eq!(get_one(&dir.0, &keys[0], true).items.len(), 1);
    }

    #[tokio::test]
    async fn the_tools_are_registered_and_answer() {
        let dir = Dir::new();
        dir.write("a.txt", b"one");
        let connector = super::super::LocalFsConnector::new();
        let call = |name: &'static str, args: Value| {
            let connector = connector.clone();
            async move {
                connector
                    .call_tool(CallToolRequestParam {
                        name: name.into(),
                        arguments: args.as_object().cloned(),
                    })
                    .await
                    .unwrap()
                    .structured_content
                    .unwrap()
            }
        };
        let path = dir.0.to_str().unwrap();
        let described = call("describe", json!({})).await;
        assert_eq!(described["kinds"][0]["listing"], "full");
        let page = call("list", json!({"path": path})).await;
        assert_eq!(page["items"][0]["key"], "a.txt");
        let got = call("get", json!({"path": path, "item_ref": "a.txt"})).await;
        assert!(get_answer_from_value(got).is_ok());
        let tools = connector.list_tools(None).await.unwrap().tools;
        for name in ["describe", "list", "get", "list_files"] {
            assert!(tools.iter().any(|tool| tool.name == name), "{name}");
        }
    }
}
