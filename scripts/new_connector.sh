#!/usr/bin/env bash
# make new-connector NAME=teams SHAPE=conversation PROVIDER=microsoft
#
# Writes a kit connector (backend docs/plans/source-network/connector-kit-spec.md section 7):
# connectors/<name>/{mod.rs,item_v2.rs} with describe/list/get wired to SourceHttp and map/acl
# stubs, the feature and registration lines, the replay and conformance lines, and
# tests/fixtures/<name>/scenario.json naming what to record. Writes no backend code; a new
# provider adapter is a separate backend step (spec section 5).
set -euo pipefail

name="${NAME:-}"; shape="${SHAPE:-}"; provider="${PROVIDER:-}"
die() { echo "new-connector: $*" >&2; exit 1; }
[[ "$name" =~ ^[a-z][a-z0-9_]*$ ]] || die "NAME must be lower snake case (got '$name')"
case "$shape" in
  document) Shape=Document ;; conversation) Shape=Conversation ;; record) Shape=Record ;;
  mail_thread) Shape=MailThread ;; transcript) Shape=Transcript ;;
  *) die "SHAPE must be document, conversation, record, mail_thread or transcript (got '$shape')" ;;
esac
case "$provider" in
  microsoft|google|slack|atlassian|notion|reddit) auth="AuthKind::Oauth"; prov="Some(\"$provider\".into())" ;;
  token) auth="AuthKind::Token"; prov="None" ;;
  public) auth="AuthKind::Public"; prov="None" ;;
  *) die "PROVIDER must be microsoft, google, slack, atlassian, notion, reddit, token or public (got '$provider')" ;;
esac

root="$(cd "$(dirname "$0")/.." && pwd)"
core="$root/rzn_tools_core"
dir="$core/src/connectors/$name"
feature="${name//_/-}"
type="$(echo "$name" | awk -F_ '{for (i=1;i<=NF;i++) printf toupper(substr($i,1,1)) substr($i,2)}')Connector"
[[ -e "$dir" ]] && die "$dir exists"
grep -q "^$feature = " "$core/Cargo.toml" && die "feature $feature exists"

mkdir -p "$dir" "$core/tests/fixtures/$name"

cat > "$dir/item_v2.rs" <<EOF
//! $name in \`rzn.item/v2\`, $shape shape: pure mapping only. A mapping never sleeps, retries,
//! stores or refreshes a token, keeps state, decides deletes or hashes content.

use crate::item::{
    shared_item_fields, Acl, AclScope, AuthHint, AuthKind, ChangeType, Description, Item,
    KindDescription, Listing, Shape, DAY_S,
};
use serde_json::Value;

pub(super) const KIND: &str = "TODO_kind";

/// Source JSON to an item. TODO: fill the $shape shape's fields (connector-kit spec 2).
pub(super) fn map(_raw: &Value) -> Option<Item> {
    None
}

/// The source's own principals for an item, or unreadable. TODO (spec 4.3); never widen.
pub(super) fn acl(_raw: &Value) -> Acl {
    Acl::unreadable("permissions are not mapped yet")
}

pub(super) fn description() -> Description {
    Description::new(
        "$name",
        vec![KindDescription {
            kind: KIND.into(),
            identity: "$name:TODO:<id>".into(),
            listing: Listing::Full,
            change_types: ChangeType::all(),
            get_batch_max: 1,
            scopes: Vec::new(),
            list_tool: "list".into(),
            get_tool: "get".into(),
            fields: shared_item_fields(),
            shape: Some(Shape::$Shape),
            auth: Some(AuthHint { kind: $auth, provider: $prov, scopes: Vec::new() }),
            delta: None,
            // TODO: how long the marker may be trusted: what change does it miss?
            recheck_interval_s: Some(DAY_S),
            rate: None,
            acl: Some(AclScope::Item),
        }],
    )
}
EOF

cat > "$dir/mod.rs" <<EOF
//! $name as a source: \`describe\`, \`list\`, \`get\` over the shared [\`SourceHttp\`] client.

mod item_v2;

use async_trait::async_trait;
use rmcp::model::*;
use serde_json::json;
use std::borrow::Cow;
use std::sync::Arc;

use crate::auth::AuthDetails;
use crate::error::ConnectorError;
use crate::http::{Egress, HttpClient};
use crate::source_http::SourceHttp;
use crate::utils::structured_result;
use crate::Connector;

pub struct $type {
    http: Arc<SourceHttp>,
    auth: AuthDetails,
}

impl $type {
    pub async fn new(auth: AuthDetails) -> Result<Self, ConnectorError> {
        let client = HttpClient::new(Egress::from_auth(&auth)?, |b| b.user_agent("rzn-tools $name"))?;
        Ok(Self { http: Arc::new(SourceHttp::live(client, None)), auth })
    }

    pub fn replay(http: SourceHttp) -> Result<Self, ConnectorError> {
        Ok(Self { http: Arc::new(http), auth: AuthDetails::new() })
    }

    fn token(&self) -> Option<&str> {
        self.auth.get("access_token").map(String::as_str)
    }
}

fn tool(name: &'static str, category: &str) -> Tool {
    Tool {
        name: Cow::Borrowed(name),
        title: None,
        description: Some(Cow::Borrowed("TODO")),
        input_schema: Arc::new(
            json!({"type": "object", "properties": {"cursor": {"type": "string"}, "since": {"type": "string"},
                "item_ref": {"type": "string"}},
                "_meta": {"category": category, "supports_output_format": false}})
            .as_object()
            .expect("schema object")
            .clone(),
        ),
        output_schema: None,
        annotations: None,
        icons: None,
    }
}

#[async_trait]
impl Connector for $type {
    fn name(&self) -> &'static str {
        "$name"
    }

    fn description(&self) -> &'static str {
        "$name as a source ($shape shape)."
    }

    fn requires_auth(&self) -> bool {
        true
    }

    async fn list_tools(&self, _: Option<PaginatedRequestParam>) -> Result<ListToolsResult, ConnectorError> {
        Ok(ListToolsResult {
            tools: vec![tool("describe", "describe"), tool("list", "list"), tool("get", "get")],
            next_cursor: None,
        })
    }

    async fn call_tool(&self, request: CallToolRequestParam) -> Result<CallToolResult, ConnectorError> {
        let _ = (&self.http, self.token(), item_v2::map, item_v2::acl);
        match request.name.as_ref() {
            "describe" => structured_result(&item_v2::description()),
            // TODO: one API page through self.http.get_json(url, query, self.token()), mapped
            // with item_v2::map and item_v2::acl.
            _ => Err(ConnectorError::ToolNotFound),
        }
    }

    async fn get_auth_details(&self) -> Result<AuthDetails, ConnectorError> {
        Ok(self.auth.clone())
    }

    async fn set_auth_details(&mut self, details: AuthDetails) -> Result<(), ConnectorError> {
        self.auth = details;
        Ok(())
    }

    async fn test_auth(&self) -> Result<(), ConnectorError> {
        Ok(())
    }

    fn config_schema(&self) -> crate::capabilities::ConnectorConfigSchema {
        crate::capabilities::ConnectorConfigSchema { fields: Vec::new() }
    }
}
EOF

cat > "$core/tests/fixtures/$name/scenario.json" <<EOF
{
  "note": "Record each directory once against a test account: RZN_RECORD=tests/fixtures/$name/<dir> with the list/get calls below. The scrubber removes tokens, emails and names; conformance C9 refuses anything it missed. Then RZN_BLESS=1 writes items/.",
  "full": {"dir": "full", "list_args": {}, "keys": []},
  "delta": {"dir": "delta", "list_args": {}, "expect": {"created": [], "edited": [], "removed": []}},
  "gone": {"dir": "delta", "keys": []},
  "acl": {"after": "acl_after", "widened": [], "narrowed": [], "unreadable": []},
  "rate": {"dir": "rate", "get": "", "retry_after_s": 45}
}
EOF

python3 - "$core" "$name" "$feature" "$type" <<'PY'
import sys, re
core, name, feature, typ = sys.argv[1:]
def edit(path, anchor, line, before=False):
    text = open(path).read()
    if line.strip() in text:
        return
    assert anchor in text, f"{path}: anchor {anchor!r} missing"
    text = text.replace(anchor, (line + anchor) if before else (anchor + line), 1)
    open(path, "w").write(text)
edit(f"{core}/Cargo.toml", "\nslack = []\n", f"{feature} = []\n")
edit(f"{core}/src/connectors/mod.rs", "\n/// A kit connector answering only", f'\n#[cfg(feature = "{feature}")]\npub mod {name};\n', before=True)
edit(f"{core}/src/connectors/mod.rs", "        // new-connector: replay\n",
     f'        #[cfg(feature = "{feature}")]\n        "{name}" => Some({name}::{typ}::replay(http).map(|c| Box::new(c) as Box<dyn crate::Connector>)),\n', before=True)
edit(f"{core}/src/lib.rs", "\n    #[cfg(feature = \"slack\")]\n",
     f'\n    #[cfg(feature = "{feature}")]\n    register_async!(connectors::{name}::{typ}::new(auth::AuthDetails::new()).await);\n', before=True)
edit(f"{core}/tests/connector_conformance.rs", "        // new-connector: feature\n",
     f'        feature = "{feature}",\n', before=True)
edit(f"{core}/tests/connector_conformance.rs", "// new-connector: conformance\n",
     f'conformance!("{feature}", {name});\n', before=True)
PY

echo "new-connector: wrote $dir and tests/fixtures/$name; feature '$feature'."
echo "Next: map and acl in item_v2.rs, list/get in mod.rs, record fixtures, then"
echo "  make test CARGO_ARGS='-p rzn_tools_core --no-default-features --features $feature --test connector_conformance'"
