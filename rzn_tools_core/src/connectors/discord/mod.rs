//! Discord: the agent tools (servers, channels, messages, search, send) and the source tools
//! (`describe`, `list`, `get`, `principals`; `source.rs`, `item_v2.rs`). Every read goes through
//! the shared [`SourceHttp`] client under `Authorization: Bot <token>`, which paces and types
//! failures; this connector never sleeps or retries. Replaces the serenity client.

mod item_v2;
mod source;

use async_trait::async_trait;
use rmcp::model::*;
use serde_json::{json, Map, Value};
use std::borrow::Cow;
use std::sync::{Arc, Mutex};

use crate::auth::AuthDetails;
use crate::capabilities::{ConnectorConfigSchema, Field, FieldType};
use crate::error::ConnectorError;
use crate::http::{Egress, HttpClient};
use crate::source_http::{bad_argument, failure, into_connector_error, SourceHttp};
use crate::utils::{structured_result, structured_result_with_text};
use crate::Connector;
use source::{Source, API};

#[derive(Clone)]
pub struct DiscordConnector {
    client: HttpClient,
    auth: AuthDetails,
    /// The paced client, built on first use and rebuilt when the auth (its proxy) changes; a
    /// replay client for fixtures never is.
    http: Arc<Mutex<Option<Arc<SourceHttp>>>>,
    replay: bool,
}

impl DiscordConnector {
    pub async fn new(auth: AuthDetails) -> Result<Self, ConnectorError> {
        let client = HttpClient::new(Egress::from_auth(&auth)?, |b| {
            b.user_agent("rzn-datasourcer/0.1 discord-connector")
        })?;
        Ok(Self {
            client,
            auth,
            http: Arc::default(),
            replay: false,
        })
    }

    /// A connector that answers only from recorded exchanges (conformance fixtures).
    pub fn replay(http: SourceHttp) -> Result<Self, ConnectorError> {
        let client = HttpClient::new(Egress::default(), |b| b)?;
        let mut auth = AuthDetails::new();
        auth.insert("access_token".into(), "fixture".into());
        Ok(Self {
            client,
            auth,
            http: Arc::new(Mutex::new(Some(Arc::new(http)))),
            replay: true,
        })
    }

    fn http(&self) -> Arc<SourceHttp> {
        let mut slot = self
            .http
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        slot.get_or_insert_with(|| {
            Arc::new(SourceHttp::live(self.client.clone(), Some(item_v2::RATE)).with_scheme("Bot"))
        })
        .clone()
    }

    /// The bot token the host handed for this call (`access_token`, D-115), a configured
    /// `token` or `bot_token`, or, on the desktop and CLI only, `DISCORD_TOKEN`.
    fn resolve_token(&self) -> Option<String> {
        ["access_token", "token", "bot_token"]
            .iter()
            .find_map(|name| self.auth.get(*name).cloned())
            .or_else(|| {
                (!self.replay)
                    .then(|| std::env::var("DISCORD_TOKEN").ok())
                    .flatten()
            })
    }

    async fn read(&self, path: &str, query: &[(&str, String)]) -> Result<Value, ConnectorError> {
        let token = self.resolve_token().ok_or_else(|| {
            ConnectorError::Authentication("Discord bot token not configured".to_string())
        })?;
        let http = self.http();
        Source {
            http: &http,
            token: Some(&token),
        }
        .call(path, query)
        .await
        .map_err(into_connector_error)
    }

    async fn source_tool(
        &self,
        name: &str,
        args: &Map<String, Value>,
    ) -> Result<CallToolResult, ConnectorError> {
        let token = self.resolve_token();
        let http = self.http();
        let source = Source {
            http: &http,
            token: token.as_deref(),
        };
        match name {
            "list" => structured_result(&source.list(args).await.map_err(bad_argument)?),
            "principals" => {
                structured_result(&source.principals(args).await.map_err(bad_argument)?)
            }
            _ => {
                let keys = source::get_keys(args);
                if keys.is_empty() || keys.len() > source::GET_BATCH_MAX as usize {
                    return Err(ConnectorError::InvalidParams(format!(
                        "get takes item_ref or 1 to {} item_refs",
                        source::GET_BATCH_MAX
                    )));
                }
                structured_result(&source.get(&keys).await)
            }
        }
    }

    /// `send_message` is the one write: a POST the paced read client does not carry, made once
    /// on the shared client with no retry.
    async fn send_message(&self, channel_id: &str, content: &str) -> Result<Value, ConnectorError> {
        let token = self.resolve_token().ok_or_else(|| {
            ConnectorError::Authentication("Discord bot token not configured".to_string())
        })?;
        let response = self
            .client
            .post(format!("{API}/channels/{channel_id}/messages"))
            .header("Authorization", format!("Bot {token}"))
            .json(&json!({ "content": content }))
            .send()
            .await
            .map_err(|e| ConnectorError::Other(e.to_string()))?;
        let status = response.status();
        let body: Value = response.json().await.unwrap_or(Value::Null);
        match status.as_u16() {
            200..=299 => Ok(body),
            401 => Err(ConnectorError::Authentication(
                "Discord refused the bot token".into(),
            )),
            code => Err(ConnectorError::Other(
                failure(
                    crate::item::GetErrorClass::Permanent,
                    None,
                    format!("send_message answered {code}: {body}"),
                )
                .to_string(),
            )),
        }
    }
}

fn tool(name: &'static str, description: &'static str, schema: Value) -> Tool {
    Tool {
        name: Cow::Borrowed(name),
        title: None,
        description: Some(Cow::Borrowed(description)),
        input_schema: Arc::new(schema.as_object().expect("Schema object").clone()),
        output_schema: None,
        annotations: None,
        icons: None,
    }
}

fn tools() -> Vec<Tool> {
    let meta = |category: &str| json!({"category": category, "supports_output_format": false});
    let id = |what: &str| json!({"type": "string", "description": format!("ID of the {what} (a snowflake)")});
    vec![
        tool(
            "describe",
            "What this connector gives an index: per item kind (thread, channel_day), the identity rule, shape, auth, delta, rate and permission hints. Returns rzn.describe/v2.",
            json!({"type": "object", "properties": {}, "_meta": meta("describe")}),
        ),
        tool(
            "list",
            "One page of a server's items as rzn.items/v2 entries: a thread per thread channel or forum post, a channel_day per text channel and UTC day of messages outside threads. With since (Unix seconds, the last page's state) only the last 7 days' changes. stop_reason limit means a channel could not be read whole.",
            json!({"type": "object", "properties": {
                "guild_id": id("server"),
                "channels": {"type": "array", "items": {"type": "string"}, "description": "Channel ids; all the bot can view when absent. Only a listing that names them, by a bot with Manage Threads, is full: a key missing from it was deleted"},
                "since": {"type": "string"},
                "cursor": {"type": "string"},
                "limit": {"type": "integer"}
            }, "required": ["guild_id"], "_meta": meta("list")}),
        ),
        tool(
            "get",
            "Whole items by key (item_ref, or up to 20 item_refs): a thread with its messages or a channel day. Answers items, gone keys and typed failures.",
            json!({"type": "object", "properties": {
                "item_ref": {"type": "string"},
                "item_refs": {"type": "array", "items": {"type": "string"}}
            }, "_meta": meta("get")}),
        ),
        tool(
            "principals",
            "The roles that channel permissions name, as principal groups with their member ids, plus a principal per member. Needs the server members intent.",
            json!({"type": "object", "properties": {"guild_id": id("server")},
                   "required": ["guild_id"], "_meta": meta("list")}),
        ),
        tool(
            "list_servers",
            "List servers (guilds) the bot is in. Use when you need a guild_id.",
            json!({"type": "object", "properties": {}}),
        ),
        tool(
            "get_server_info",
            "Get server details by guild_id.",
            json!({"type": "object", "properties": {"guild_id": id("server")}, "required": ["guild_id"]}),
        ),
        tool(
            "list_channels",
            "List the channels of a server the bot can view. Use when you need a channel_id.",
            json!({"type": "object", "properties": {"guild_id": id("server")}, "required": ["guild_id"]}),
        ),
        tool(
            "read_messages",
            "Read the most recent messages of a channel, newest first, 100 at most. cursor is the id of the oldest message of the previous call.",
            json!({"type": "object", "properties": {
                "channel_id": id("channel"),
                "limit": {"type": "integer", "minimum": 1, "maximum": 100},
                "cursor": {"type": "string"}
            }, "required": ["channel_id"]}),
        ),
        tool(
            "search_messages",
            "Search the most recent messages of a channel for a keyword.",
            json!({"type": "object", "properties": {
                "channel_id": id("channel"),
                "query": {"type": "string"},
                "limit": {"type": "integer", "minimum": 1, "maximum": 100}
            }, "required": ["channel_id", "query"]}),
        ),
        tool(
            "send_message",
            "Send a message to a channel as the bot.",
            json!({"type": "object", "properties": {
                "channel_id": id("channel"),
                "content": {"type": "string"}
            }, "required": ["channel_id", "content"]}),
        ),
    ]
}

fn required(args: &Map<String, Value>, name: &str) -> Result<String, ConnectorError> {
    item_v2::text_of(&Value::Object(args.clone()), name)
        .ok_or_else(|| ConnectorError::InvalidParams(format!("{name} is required")))
}

fn plain_message(m: &Value) -> Value {
    json!({
        "id": item_v2::id(m),
        "author": m.pointer("/author/username"),
        "content": m.get("content"),
        "timestamp": m.get("timestamp"),
    })
}

#[async_trait]
impl Connector for DiscordConnector {
    fn name(&self) -> &'static str {
        "discord"
    }

    fn description(&self) -> &'static str {
        "Interact with Discord servers, channels, and messages"
    }

    fn display_name(&self) -> &'static str {
        "Discord"
    }

    fn icon(&self) -> &'static str {
        "discord"
    }

    fn categories(&self) -> Vec<&'static str> {
        vec!["communication", "community"]
    }

    fn requires_auth(&self) -> bool {
        true
    }

    async fn get_auth_details(&self) -> Result<AuthDetails, ConnectorError> {
        Ok(self.auth.clone())
    }

    async fn set_auth_details(&mut self, details: AuthDetails) -> Result<(), ConnectorError> {
        self.client.apply_auth(&details)?;
        self.auth = details;
        if !self.replay {
            *self
                .http
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()) = None;
        }
        Ok(())
    }

    async fn test_auth(&self) -> Result<(), ConnectorError> {
        self.read("/users/@me", &[]).await.map(|_| ())
    }

    fn config_schema(&self) -> ConnectorConfigSchema {
        ConnectorConfigSchema {
            fields: vec![Field {
                name: "token".to_string(),
                label: "Bot Token".to_string(),
                field_type: FieldType::Secret,
                required: true,
                description: Some("Discord bot token. The bot needs View Channels and Read Message History, and the Message Content and Server Members privileged intents.".to_string()),
                options: None,
            }],
        }
    }

    async fn list_tools(
        &self,
        _request: Option<PaginatedRequestParam>,
    ) -> Result<ListToolsResult, ConnectorError> {
        Ok(ListToolsResult {
            tools: tools(),
            next_cursor: None,
        })
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParam,
    ) -> Result<CallToolResult, ConnectorError> {
        let args = request.arguments.unwrap_or_default();
        match request.name.as_ref() {
            "describe" => structured_result(&item_v2::description()),
            name @ ("list" | "get" | "principals") => self.source_tool(name, &args).await,
            "list_servers" => {
                let guilds = self.read("/users/@me/guilds", &[]).await?;
                let data: Vec<Value> = guilds
                    .as_array()
                    .into_iter()
                    .flatten()
                    .map(|g| json!({"id": g.get("id"), "name": g.get("name")}))
                    .collect();
                structured_result_with_text(&data, Some(serde_json::to_string(&data)?))
            }
            "get_server_info" => {
                let id = required(&args, "guild_id")?;
                let g = self
                    .read(&format!("/guilds/{id}"), &[("with_counts", "true".into())])
                    .await?;
                let data = json!({
                    "id": g.get("id"), "name": g.get("name"), "description": g.get("description"),
                    "member_count": g.get("approximate_member_count"), "owner_id": g.get("owner_id"),
                });
                structured_result_with_text(&data, Some(serde_json::to_string(&data)?))
            }
            "list_channels" => {
                let id = required(&args, "guild_id")?;
                let channels = self.read(&format!("/guilds/{id}/channels"), &[]).await?;
                let data: Vec<Value> = channels
                    .as_array()
                    .into_iter()
                    .flatten()
                    .map(|c| json!({"id": c.get("id"), "name": c.get("name"), "type": c.get("type")}))
                    .collect();
                structured_result_with_text(&data, Some(serde_json::to_string(&data)?))
            }
            "read_messages" => {
                let channel = required(&args, "channel_id")?;
                let limit = args
                    .get("limit")
                    .and_then(Value::as_u64)
                    .unwrap_or(50)
                    .clamp(1, 100);
                let mut query = vec![("limit", limit.to_string())];
                if let Some(before) = item_v2::text_of(&Value::Object(args.clone()), "cursor") {
                    query.push(("before", before));
                }
                let messages = self
                    .read(&format!("/channels/{channel}/messages"), &query)
                    .await?;
                let page: Vec<Value> = messages
                    .as_array()
                    .into_iter()
                    .flatten()
                    .map(plain_message)
                    .collect();
                let next = (page.len() as u64 >= limit)
                    .then(|| page.last().and_then(|m| m.get("id").cloned()))
                    .flatten();
                let data = json!({"messages": page, "next_cursor": next});
                structured_result_with_text(&data, Some(serde_json::to_string(&data)?))
            }
            "search_messages" => {
                let channel = required(&args, "channel_id")?;
                let query = required(&args, "query")?;
                let limit = args
                    .get("limit")
                    .and_then(Value::as_u64)
                    .unwrap_or(100)
                    .clamp(1, 100);
                let messages = self
                    .read(
                        &format!("/channels/{channel}/messages"),
                        &[("limit", limit.to_string())],
                    )
                    .await?;
                let needle = query.to_lowercase();
                let results: Vec<Value> = messages
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter(|m| {
                        item_v2::text_of(m, "content")
                            .is_some_and(|c| c.to_lowercase().contains(&needle))
                    })
                    .map(plain_message)
                    .collect();
                let data = json!({"query": query, "results": results});
                structured_result_with_text(&data, Some(serde_json::to_string(&data)?))
            }
            "send_message" => {
                let channel = required(&args, "channel_id")?;
                let content = required(&args, "content")?;
                let sent = self.send_message(&channel, &content).await?;
                let data =
                    json!({"id": sent.get("id"), "content": sent.get("content"), "status": "sent"});
                structured_result_with_text(&data, Some(serde_json::to_string(&data)?))
            }
            _ => Err(ConnectorError::ToolNotFound),
        }
    }
}
