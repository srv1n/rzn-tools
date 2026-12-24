use async_trait::async_trait;
use rmcp::model::*;
use serde_json::json;
use std::borrow::Cow;
use std::sync::Arc;

// Bring the SDK into scope behind feature to ensure the crate is referenced when enabled.
#[allow(unused_imports)]
use graph_rs_sdk as graph;
#[allow(unused_imports)]
use graph_rs_sdk::prelude::Graph;

use crate::auth::AuthDetails;
use crate::capabilities::{ConnectorConfigSchema, Field, FieldType};
use crate::error::ConnectorError;
use crate::http::Egress;
use crate::utils::{collect_paginated_with_cursor, structured_result_with_text, Page};
use crate::Connector;
use crate::{
    auth_store::{AuthStore, FileAuthStore, REFRESH_TIMEOUT},
    oauth,
};
#[allow(unused_imports)]
use graph_rs_sdk::http::traits::AsyncIterator;
#[allow(unused_imports)]
use graph_rs_sdk::http::NextSession;

/// The fields that belong to one login, and must not be mixed with another's.
const TOKEN_FIELDS: [&str; 4] = ["access_token", "refresh_token", "expires_in", "expires_at"];

pub struct GraphConnector {
    /// Held across a refresh, so that overlapping calls send one.
    auth: tokio::sync::Mutex<AuthDetails>,
    store: FileAuthStore,
    authority: String,
}

fn has_login(auth: &AuthDetails) -> bool {
    auth.contains_key("access_token") || auth.contains_key("refresh_token")
}

fn login_fields(auth: &AuthDetails) -> AuthDetails {
    TOKEN_FIELDS
        .iter()
        .filter_map(|name| Some((name.to_string(), auth.get(*name)?.clone())))
        .collect()
}

impl GraphConnector {
    pub async fn new(auth: AuthDetails) -> Result<Self, ConnectorError> {
        Ok(Self {
            auth: tokio::sync::Mutex::new(auth),
            store: FileAuthStore::new_default(),
            authority: oauth::MS_AUTHORITY.to_string(),
        })
    }

    /// A usable access token. The login this connector was given wins over the stored default one,
    /// which may be another account; a refreshed token goes back to where the login came from.
    async fn access_token(&self) -> Result<String, ConnectorError> {
        let mut own = self.auth.lock().await;
        let own_login = has_login(&own);
        let mut auth = own.clone();
        if let Some(stored) = self.store.load(self.name()) {
            for (k, v) in stored.iter() {
                if !(own_login && TOKEN_FIELDS.contains(&k.as_str())) {
                    auth.entry(k.clone()).or_insert_with(|| v.clone());
                }
            }
        }
        if !has_login(&auth) {
            return Err(ConnectorError::Authentication(
                "Microsoft Graph auth not configured".into(),
            ));
        }
        if let Some(token) = oauth::live_ms_access(&auth) {
            return Ok(token.clone());
        }

        let key = if own_login {
            // None: a host or an unsaved login gave it, and it stays out of the store.
            self.store.find_key(self.name(), |stored| {
                stored.get("refresh_token") == auth.get("refresh_token")
            })
        } else {
            Some(self.name().to_string())
        };
        // A lock or a save that fails is not fatal: Microsoft leaves the old refresh token valid.
        let mut _across_processes = None;
        if let Some(key) = &key {
            match self.store.lock_refresh().await {
                Ok(lock) => _across_processes = Some(lock),
                Err(error) => tracing::warn!(%error, "refreshing Microsoft Graph without the lock"),
            }
            // Another process may have refreshed it since.
            if let Some(stored) = self.store.load(key) {
                for (k, v) in login_fields(&stored).iter() {
                    auth.insert(k.clone(), v.clone());
                }
            }
        }
        let before = auth.clone();
        let refresh = oauth::ensure_ms_access_at(&self.authority, &mut auth);
        let token = tokio::time::timeout(REFRESH_TIMEOUT, refresh)
            .await
            .map_err(|_| ConnectorError::Other("Microsoft's token endpoint timed out".into()))??;
        let tokens = login_fields(&auth);
        if own_login {
            for (k, v) in tokens.iter() {
                own.insert(k.clone(), v.clone());
            }
        }
        if let (Some(key), Some(spent), true) = (key, before.get("refresh_token"), auth != before) {
            let spent = ("refresh_token", spent.as_str());
            if let Err(error) = self.store.save_refreshed(&key, spent, &tokens) {
                tracing::warn!(%error, "refreshed Microsoft Graph tokens were not saved");
            }
        }
        Ok(token)
    }
}

#[async_trait]
impl Connector for GraphConnector {
    fn name(&self) -> &'static str {
        "microsoft-graph"
    }

    fn description(&self) -> &'static str {
        "Microsoft Graph Outlook mail and calendar, including drafts, sends, and attachments."
    }

    fn display_name(&self) -> &'static str {
        "Microsoft Graph"
    }

    fn icon(&self) -> &'static str {
        "microsoft"
    }

    fn categories(&self) -> Vec<&'static str> {
        vec!["productivity", "email", "calendar", "storage"]
    }

    fn requires_auth(&self) -> bool {
        true
    }

    async fn list_tools(
        &self,
        _request: Option<PaginatedRequestParam>,
    ) -> Result<ListToolsResult, ConnectorError> {
        let tools = vec![
            Tool {
                name: Cow::Borrowed("list_messages"),
                title: None,
                description: Some(Cow::Borrowed(
                    "List Outlook messages (requires explicit user permission).",
                )),
                input_schema: Arc::new(
	                    json!({
	                        "type": "object",
	                        "properties": {
	                            "top": { "type": "integer", "description": "Total messages to return (default 10, max 5000). Connector paginates internally.", "minimum": 1, "maximum": 5000 },
	                            "next_link": { "type": "string", "description": "Optional cursor from a previous response (@odata.nextLink)." }
	                        ,
	                            "response_format": { "type": "string", "enum": ["concise","detailed"], "description": "Default concise." }
	                        },
	                        "required": []
	}).as_object().expect("Schema object").clone()
                ),
                output_schema: None,
                annotations: None,
                icons: None,
            },
            Tool {
                name: Cow::Borrowed("list_events"),
                title: None,
                description: Some(Cow::Borrowed(
                    "List Outlook calendar events (requires explicit user permission).",
                )),
                input_schema: Arc::new(
	                    json!({
	                        "type": "object",
	                        "properties": {
	                            "days_ahead": { "type": "integer", "description": "Window in days", "minimum": 1, "maximum": 30 }
	                            ,
	                            "limit": { "type": "integer", "description": "Total events to return (default 25, max 5000). Connector paginates internally.", "minimum": 1, "maximum": 5000 },
	                            "next_link": { "type": "string", "description": "Optional cursor from a previous response (@odata.nextLink)." }
	                        ,
	                            "response_format": { "type": "string", "enum": ["concise","detailed"], "description": "Default concise." }
	                        },
	                        "required": []
	}).as_object().expect("Schema object").clone()
                ),
                output_schema: None,
                annotations: None,
                icons: None,
            },
            Tool { name: Cow::Borrowed("get_message"), title: None, description: Some(Cow::Borrowed("Get a message by ID (requires explicit user permission).")), input_schema: Arc::new(json!({"type":"object","properties":{"message_id":{"type":"string"}},"required":["message_id"]}).as_object().expect("Schema object").clone()), output_schema: None, annotations: None, icons: None },
            Tool { name: Cow::Borrowed("send_mail"), title: None, description: Some(Cow::Borrowed("Send email (requires explicit user permission).")), input_schema: Arc::new(json!({"type":"object","properties":{"to":{"type":"array","items":{"type":"string"}},"subject":{"type":"string"},"body_text":{"type":"string"}},"required":["to","subject","body_text"]}).as_object().expect("Schema object").clone()), output_schema: None, annotations: None, icons: None },
            Tool { name: Cow::Borrowed("create_draft"), title: None, description: Some(Cow::Borrowed("Create draft email (requires explicit user permission).")), input_schema: Arc::new(json!({"type":"object","properties":{"to":{"type":"array","items":{"type":"string"}},"subject":{"type":"string"},"body_text":{"type":"string"}},"required":["to","subject","body_text"]}).as_object().expect("Schema object").clone()), output_schema: None, annotations: None, icons: None },
            Tool { name: Cow::Borrowed("upload_attachment_large"), title: None, description: Some(Cow::Borrowed("Upload attachment to draft (requires explicit user permission).")), input_schema: Arc::new(json!({"type":"object","properties":{"message_id":{"type":"string"},"filename":{"type":"string"},"mime_type":{"type":"string"},"data_base64":{"type":"string"}},"required":["message_id","filename","mime_type","data_base64"]}).as_object().expect("Schema object").clone()), output_schema: None, annotations: None, icons: None },
            Tool { name: Cow::Borrowed("send_draft"), title: None, description: Some(Cow::Borrowed("Send draft email (requires explicit user permission).")), input_schema: Arc::new(json!({"type":"object","properties":{"message_id":{"type":"string"}},"required":["message_id"]}).as_object().expect("Schema object").clone()), output_schema: None, annotations: None, icons: None },
            Tool { name: Cow::Borrowed("upload_attachment_large_from_path"), title: None, description: Some(Cow::Borrowed("Upload attachment from file path (requires explicit user permission).")), input_schema: Arc::new(json!({"type":"object","properties":{"message_id":{"type":"string"},"file_path":{"type":"string"},"filename":{"type":"string"},"mime_type":{"type":"string"}},"required":["message_id","file_path"]}).as_object().expect("Schema object").clone()), output_schema: None, annotations: None, icons: None },
            Tool {
                name: Cow::Borrowed("auth_start"),
                title: None,
                description: Some(Cow::Borrowed(
                    "Start device authorization (returns user_code and verification URL).",
                )),
                input_schema: Arc::new(
                    json!({
                        "type":"object",
                        "properties":{
                            "tenant_id": {"type":"string"},
                            "client_id": {"type":"string"},
                            "scopes": {"type":"string", "description": "space-separated, e.g. Mail.Read Calendars.Read"}
                        }
                    }).as_object().expect("Schema object").clone()
                ),
                output_schema: None,
                annotations: None,
                icons: None,
            },
            Tool {
                name: Cow::Borrowed("auth_poll"),
                title: None,
                description: Some(Cow::Borrowed(
                    "Check a device sign-in once. `status` is `granted` (the tokens follow), `pending` (check again after the `interval` that auth_start gave), `slow_down` (check again, 5 seconds slower), `denied`, or `expired` (call auth_start again).",
                )),
                input_schema: Arc::new(
                    json!({
                        "type":"object",
                        "properties":{
                            "tenant_id": {"type":"string"},
                            "client_id": {"type":"string"},
                            "device_code": {"type":"string"}
                        },
                        "required":["client_id","device_code"]
                    }).as_object().expect("Schema object").clone()
                ),
                output_schema: None,
                annotations: None,
                icons: None,
            },
        ];

        Ok(ListToolsResult {
            tools,
            next_cursor: None,
        })
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParam,
    ) -> Result<CallToolResult, ConnectorError> {
        let args = request.arguments.unwrap_or_default();
        match request.name.as_ref() {
            #[cfg(feature = "llm-macros")]
            "send_with_attachments" => {
                let to = args.get("to").and_then(|v| v.as_array()).ok_or(
                    crate::error::ConnectorError::InvalidParams(
                        "to must be array of emails".into(),
                    ),
                )?;
                let to_list: Vec<String> = to
                    .iter()
                    .filter_map(|v| v.as_str().map(|s| s.to_string()))
                    .collect();
                let subject = args
                    .get("subject")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                let body_text = args
                    .get("body_text")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                let token = self.access_token().await?;
                let client = Graph::new_async(&token);
                let to_recipients: Vec<serde_json::Value> = to_list
                    .into_iter()
                    .map(|email| serde_json::json!({"emailAddress": {"address": email}}))
                    .collect();
                let payload = serde_json::json!({"subject": subject, "body": {"contentType": "Text", "content": body_text}, "toRecipients": to_recipients});
                let resp = client
                    .v1()
                    .me()
                    .messages()
                    .create_messages(&payload)
                    .send()
                    .await
                    .map_err(|e| {
                        crate::error::ConnectorError::Other(format!(
                            "graph create draft error: {}",
                            e
                        ))
                    })?;
                let v: serde_json::Value = resp.into_body();
                let message_id = v
                    .get("id")
                    .and_then(|x| x.as_str())
                    .ok_or(crate::error::ConnectorError::Other(
                        "missing message id".into(),
                    ))?
                    .to_string();
                if let Some(atts) = args.get("attachments").and_then(|v| v.as_array()) {
                    let async_client = Graph::new_async(&token);
                    for a in atts {
                        let fp = a.get("file_path").and_then(|v| v.as_str());
                        let (file_path, size, name, mime) = if let Some(path) = fp {
                            let meta = std::fs::metadata(path).map_err(|e| {
                                crate::error::ConnectorError::Other(format!("stat file: {}", e))
                            })?;
                            let name = a
                                .get("filename")
                                .and_then(|v| v.as_str())
                                .or_else(|| {
                                    std::path::Path::new(path)
                                        .file_name()
                                        .and_then(|s| s.to_str())
                                })
                                .unwrap_or("attachment.bin")
                                .to_string();
                            let mime = a
                                .get("mime_type")
                                .and_then(|v| v.as_str())
                                .unwrap_or("application/octet-stream")
                                .to_string();
                            (path.to_string(), meta.len(), name, mime)
                        } else {
                            let data_b64 = a.get("data_base64").and_then(|v| v.as_str()).ok_or(
                                crate::error::ConnectorError::InvalidParams(
                                    "attachment requires data_base64 or file_path".into(),
                                ),
                            )?;
                            let mime = a
                                .get("mime_type")
                                .and_then(|v| v.as_str())
                                .unwrap_or("application/octet-stream")
                                .to_string();
                            let name = a
                                .get("filename")
                                .and_then(|v| v.as_str())
                                .unwrap_or("attachment.bin")
                                .to_string();
                            use base64::Engine as _;
                            let bytes = base64::engine::general_purpose::STANDARD
                                .decode(data_b64)
                                .or_else(|_| {
                                    base64::engine::general_purpose::URL_SAFE.decode(data_b64)
                                })
                                .map_err(|e| {
                                    crate::error::ConnectorError::InvalidParams(format!(
                                        "base64 decode: {}",
                                        e
                                    ))
                                })?;
                            let tmp_path = std::env::temp_dir().join(format!(
                                "rzn_ms_att_{}_{}.bin",
                                name,
                                (chrono::Utc::now()
                                    .timestamp_nanos_opt()
                                    .unwrap_or(chrono::Utc::now().timestamp_millis() * 1_000_000))
                            ));
                            std::fs::write(&tmp_path, &bytes).map_err(|e| {
                                crate::error::ConnectorError::Other(format!("write temp: {}", e))
                            })?;
                            (
                                tmp_path.to_string_lossy().to_string(),
                                bytes.len() as u64,
                                name,
                                mime,
                            )
                        };
                        let body = serde_json::json!({"AttachmentItem": {"attachmentType": "file", "name": name, "size": size, "contentType": mime}});
                        let mut session = async_client
                            .v1()
                            .me()
                            .message(&message_id)
                            .attachments()
                            .create_upload_session(&file_path, &body)
                            .send()
                            .await
                            .map_err(|e| {
                                crate::error::ConnectorError::Other(format!(
                                    "graph create upload session: {}",
                                    e
                                ))
                            })?;
                        while let Some(next) = session.next().await {
                            match next {
                                Ok(graph_rs_sdk::http::NextSession::Next(_)) => {}
                                Ok(graph_rs_sdk::http::NextSession::Done(_)) => break,
                                Err(e) => {
                                    return Err(crate::error::ConnectorError::Other(format!(
                                        "upload error: {}",
                                        e
                                    )));
                                }
                            }
                        }
                    }
                }
                client
                    .v1()
                    .me()
                    .message(&message_id)
                    .send()
                    .send()
                    .await
                    .map_err(|e| {
                        crate::error::ConnectorError::Other(format!(
                            "graph send draft error: {}",
                            e
                        ))
                    })?;
                return crate::utils::structured_result_with_text(
                    &serde_json::json!({"status":"sent","message_id": message_id}),
                    None,
                );
            }

            "list_messages" => {
                let desired = args
                    .get("top")
                    .and_then(|v| v.as_i64())
                    .unwrap_or(10)
                    .clamp(1, 5_000) as usize;
                let start_link = args
                    .get("next_link")
                    .and_then(|v| v.as_str())
                    .map(str::to_string);
                let token = self.access_token().await?;

                let http = Egress::from_auth(&*self.auth.lock().await)?.client(|b| b)?;
                let concise = !matches!(
                    args.get("response_format").and_then(|v| v.as_str()),
                    Some("detailed")
                );

                let collected = collect_paginated_with_cursor(
                    desired,
                    100,
                    start_link,
                    |cursor, remaining| {
                        let token = token.clone();
                        let http = http.clone();
                        async move {
                            let per_page = (remaining as i32).clamp(1, 50);
                            let v: serde_json::Value = if let Some(next) = cursor {
                                http.get(next)
                                    .bearer_auth(&token)
                                    .send()
                                    .await
                                    .map_err(ConnectorError::HttpRequest)?
                                    .json()
                                    .await
                                    .map_err(ConnectorError::HttpRequest)?
                            } else {
                                let client = Graph::new_async(&token);
                                let resp = client
                                    .v1()
                                    .me()
                                    .messages()
                                    .list_messages()
                                    .top(&(per_page.to_string()))
                                    .send()
                                    .await
                                    .map_err(|e| {
                                        ConnectorError::Other(format!("graph error: {}", e))
                                    })?;
                                resp.into_body()
                            };

                            let items = v
                                .get("value")
                                .and_then(|vv| vv.as_array())
                                .cloned()
                                .unwrap_or_default()
                                .into_iter()
                                .map(|m| {
                                    if concise {
                                        let id = m
                                            .get("id")
                                            .and_then(|x| x.as_str())
                                            .unwrap_or_default();
                                        let subject =
                                            m.get("subject").and_then(|x| x.as_str()).unwrap_or("");
                                        let rcv =
                                            m.get("receivedDateTime").and_then(|x| x.as_str());
                                        let (from_name, from_addr) = (
                                            m.get("from")
                                                .and_then(|f| f.get("emailAddress"))
                                                .and_then(|e| e.get("name"))
                                                .and_then(|s| s.as_str())
                                                .unwrap_or(""),
                                            m.get("from")
                                                .and_then(|f| f.get("emailAddress"))
                                                .and_then(|e| e.get("address"))
                                                .and_then(|s| s.as_str())
                                                .unwrap_or(""),
                                        );
                                        let from = if from_name.is_empty() {
                                            from_addr.to_string()
                                        } else {
                                            format!("{} <{}>", from_name, from_addr)
                                        };
                                        serde_json::json!({
                                            "id": id,
                                            "subject": subject,
                                            "from": from,
                                            "receivedDateTime": rcv
                                        })
                                    } else {
                                        m
                                    }
                                })
                                .collect::<Vec<_>>();

                            Ok::<_, ConnectorError>(Page {
                                items,
                                next_cursor: v
                                    .get("@odata.nextLink")
                                    .and_then(|s| s.as_str())
                                    .map(str::to_string),
                            })
                        }
                    },
                    |m: &serde_json::Value| {
                        m.get("id").and_then(|x| x.as_str()).map(str::to_string)
                    },
                )
                .await?;

                let v = serde_json::json!({
                    "messages": collected.items,
                    "nextLink": collected.next_cursor
                });
                structured_result_with_text(&v, None)
            }
            "list_events" => {
                let token = self.access_token().await?;

                let desired = args
                    .get("limit")
                    .and_then(|v| v.as_i64())
                    .unwrap_or(25)
                    .clamp(1, 5_000) as usize;
                let start_link = args
                    .get("next_link")
                    .and_then(|v| v.as_str())
                    .map(str::to_string);

                let http = Egress::from_auth(&*self.auth.lock().await)?.client(|b| b)?;
                let concise = !matches!(
                    args.get("response_format").and_then(|v| v.as_str()),
                    Some("detailed")
                );

                let collected = collect_paginated_with_cursor(
                    desired,
                    100,
                    start_link,
                    |cursor, remaining| {
                        let token = token.clone();
                        let http = http.clone();
                        async move {
                            let per_page = (remaining as i32).clamp(1, 50);
                            let v: serde_json::Value = if let Some(next) = cursor {
                                http.get(next)
                                    .bearer_auth(&token)
                                    .send()
                                    .await
                                    .map_err(ConnectorError::HttpRequest)?
                                    .json()
                                    .await
                                    .map_err(ConnectorError::HttpRequest)?
                            } else {
                                let client = Graph::new_async(&token);
                                let resp = client
                                    .v1()
                                    .me()
                                    .events()
                                    .list_events()
                                    .top(&(per_page.to_string()))
                                    .send()
                                    .await
                                    .map_err(|e| {
                                        ConnectorError::Other(format!("graph error: {}", e))
                                    })?;
                                resp.into_body()
                            };

                            let items = v
                                .get("value")
                                .and_then(|vv| vv.as_array())
                                .cloned()
                                .unwrap_or_default()
                                .into_iter()
                                .map(|e| {
                                    if concise {
                                        let id = e
                                            .get("id")
                                            .and_then(|x| x.as_str())
                                            .unwrap_or_default();
                                        let subject =
                                            e.get("subject").and_then(|x| x.as_str()).unwrap_or("");
                                        let start = e
                                            .get("start")
                                            .and_then(|t| t.get("dateTime"))
                                            .and_then(|s| s.as_str());
                                        let end = e
                                            .get("end")
                                            .and_then(|t| t.get("dateTime"))
                                            .and_then(|s| s.as_str());
                                        serde_json::json!({
                                            "id": id,
                                            "subject": subject,
                                            "start": start,
                                            "end": end
                                        })
                                    } else {
                                        e
                                    }
                                })
                                .collect::<Vec<_>>();

                            Ok::<_, ConnectorError>(Page {
                                items,
                                next_cursor: v
                                    .get("@odata.nextLink")
                                    .and_then(|s| s.as_str())
                                    .map(str::to_string),
                            })
                        }
                    },
                    |e: &serde_json::Value| {
                        e.get("id").and_then(|x| x.as_str()).map(str::to_string)
                    },
                )
                .await?;

                let v = serde_json::json!({
                    "events": collected.items,
                    "nextLink": collected.next_cursor
                });
                structured_result_with_text(&v, None)
            }
            "get_message" => {
                let message_id = args.get("message_id").and_then(|v| v.as_str()).ok_or(
                    ConnectorError::InvalidParams("message_id is required".to_string()),
                )?;
                let token = self.access_token().await?;
                let client = Graph::new_async(&token);
                let resp = client
                    .v1()
                    .me()
                    .message(message_id)
                    .get_messages()
                    .send()
                    .await
                    .map_err(|e| ConnectorError::Other(format!("graph error: {}", e)))?;
                let v: serde_json::Value = resp.into_body();
                structured_result_with_text(&v, None)
            }
            "send_mail" => {
                let to = args.get("to").and_then(|v| v.as_array()).ok_or(
                    ConnectorError::InvalidParams("to must be array of emails".to_string()),
                )?;
                let to_list: Vec<String> = to
                    .iter()
                    .filter_map(|v| v.as_str().map(|s| s.to_string()))
                    .collect();
                if to_list.is_empty() {
                    return Err(ConnectorError::InvalidParams(
                        "at least one recipient is required".to_string(),
                    ));
                }
                let subject = args
                    .get("subject")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                let body_text = args
                    .get("body_text")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                let token = self.access_token().await?;
                let client = Graph::new_async(&token);
                let to_recipients: Vec<serde_json::Value> = to_list
                    .into_iter()
                    .map(|email| json!({"emailAddress": {"address": email}}))
                    .collect();
                let atts = args
                    .get("attachments")
                    .and_then(|v| v.as_array())
                    .map(|arr| {
                        arr.iter()
                            .filter_map(|a| {
                                let fname = a.get("filename").and_then(|v| v.as_str())?;
                                let ctype = a
                                    .get("mime_type")
                                    .and_then(|v| v.as_str())
                                    .unwrap_or("application/octet-stream");
                                let data_b64 = a.get("data_base64").and_then(|v| v.as_str())?;
                                Some(json!({
                                    "@odata.type": "#microsoft.graph.fileAttachment",
                                    "name": fname,
                                    "contentType": ctype,
                                    "contentBytes": data_b64
                                }))
                            })
                            .collect::<Vec<_>>()
                    })
                    .unwrap_or_default();
                let message = if atts.is_empty() {
                    json!({"subject": subject, "body": {"contentType": "Text", "content": body_text}, "toRecipients": to_recipients})
                } else {
                    json!({"subject": subject, "body": {"contentType": "Text", "content": body_text}, "toRecipients": to_recipients, "attachments": atts})
                };
                let payload = json!({"message": message, "saveToSentItems": true});
                client
                    .v1()
                    .me()
                    .send_mail(&payload)
                    .send()
                    .await
                    .map_err(|e| ConnectorError::Other(format!("graph sendMail error: {}", e)))?;
                structured_result_with_text(&json!({"status":"sent"}), None)
            }
            "create_draft" => {
                let to = args.get("to").and_then(|v| v.as_array()).ok_or(
                    ConnectorError::InvalidParams("to must be array of emails".to_string()),
                )?;
                let to_list: Vec<String> = to
                    .iter()
                    .filter_map(|v| v.as_str().map(|s| s.to_string()))
                    .collect();
                let subject = args
                    .get("subject")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                let body_text = args
                    .get("body_text")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                let token = self.access_token().await?;
                let client = Graph::new_async(&token);
                let to_recipients: Vec<serde_json::Value> = to_list
                    .into_iter()
                    .map(|email| json!({"emailAddress": {"address": email}}))
                    .collect();
                let payload = json!({"subject": subject, "body": {"contentType": "Text", "content": body_text}, "toRecipients": to_recipients});
                let resp = client
                    .v1()
                    .me()
                    .messages()
                    .create_messages(&payload)
                    .send()
                    .await
                    .map_err(|e| {
                        ConnectorError::Other(format!("graph create draft error: {}", e))
                    })?;
                let v: serde_json::Value = resp.into_body();
                let id = v.get("id").cloned().unwrap_or(serde_json::Value::Null);
                structured_result_with_text(&json!({"message_id": id}), None)
            }
            "upload_attachment_large" => {
                use base64::Engine as _;
                let message_id = args.get("message_id").and_then(|v| v.as_str()).ok_or(
                    ConnectorError::InvalidParams("message_id is required".to_string()),
                )?;
                let filename = args.get("filename").and_then(|v| v.as_str()).ok_or(
                    ConnectorError::InvalidParams("filename is required".to_string()),
                )?;
                let mime_type = args
                    .get("mime_type")
                    .and_then(|v| v.as_str())
                    .unwrap_or("application/octet-stream");
                let data_b64 = args.get("data_base64").and_then(|v| v.as_str()).ok_or(
                    ConnectorError::InvalidParams("data_base64 is required".to_string()),
                )?;
                let bytes = base64::engine::general_purpose::STANDARD
                    .decode(data_b64)
                    .or_else(|_| base64::engine::general_purpose::URL_SAFE.decode(data_b64))
                    .map_err(|e| ConnectorError::InvalidParams(format!("base64 decode: {}", e)))?;
                let tmp_path = std::env::temp_dir().join(format!(
                    "rzn_ms_att_{}_{}.bin",
                    message_id,
                    (chrono::Utc::now()
                        .timestamp_nanos_opt()
                        .unwrap_or(chrono::Utc::now().timestamp_millis() * 1_000_000))
                ));
                std::fs::write(&tmp_path, &bytes)
                    .map_err(|e| ConnectorError::Other(format!("write tmp: {}", e)))?;
                let size = bytes.len() as u64;
                drop(bytes);
                let token = self.access_token().await?;
                let async_client = Graph::new_async(&token);
                let body = json!({"AttachmentItem": {"attachmentType": "file", "name": filename, "size": size, "contentType": mime_type}});
                let mut session = async_client
                    .v1()
                    .me()
                    .message(message_id)
                    .attachments()
                    .create_upload_session(&tmp_path, &body)
                    .send()
                    .await
                    .map_err(|e| {
                        ConnectorError::Other(format!("graph create upload session: {}", e))
                    })?;
                while let Some(next) = session.next().await {
                    match next {
                        Ok(NextSession::Next(_)) => { /* continue */ }
                        Ok(NextSession::Done(_)) => break,
                        Err(e) => {
                            let _ = std::fs::remove_file(&tmp_path);
                            return Err(ConnectorError::Other(format!("upload error: {}", e)));
                        }
                    }
                }
                let _ = std::fs::remove_file(&tmp_path);
                structured_result_with_text(&json!({"status":"uploaded"}), None)
            }
            "upload_attachment_large_from_path" => {
                let message_id = args.get("message_id").and_then(|v| v.as_str()).ok_or(
                    ConnectorError::InvalidParams("message_id is required".to_string()),
                )?;
                let file_path = args.get("file_path").and_then(|v| v.as_str()).ok_or(
                    ConnectorError::InvalidParams("file_path is required".to_string()),
                )?;
                let filename = args.get("filename").and_then(|v| v.as_str()).or_else(|| {
                    std::path::Path::new(file_path)
                        .file_name()
                        .and_then(|s| s.to_str())
                });
                let mime_type = args
                    .get("mime_type")
                    .and_then(|v| v.as_str())
                    .unwrap_or("application/octet-stream");
                let meta = std::fs::metadata(file_path)
                    .map_err(|e| ConnectorError::Other(format!("stat file: {}", e)))?;
                let size = meta.len();
                let token = self.access_token().await?;
                let async_client = Graph::new_async(&token);
                let name = filename.unwrap_or("attachment.bin");
                let body = json!({"AttachmentItem": {"attachmentType": "file", "name": name, "size": size, "contentType": mime_type}});
                let mut session = async_client
                    .v1()
                    .me()
                    .message(message_id)
                    .attachments()
                    .create_upload_session(file_path, &body)
                    .send()
                    .await
                    .map_err(|e| {
                        ConnectorError::Other(format!("graph create upload session: {}", e))
                    })?;
                while let Some(next) = session.next().await {
                    match next {
                        Ok(NextSession::Next(_)) => { /* continue */ }
                        Ok(NextSession::Done(_)) => break,
                        Err(e) => {
                            return Err(ConnectorError::Other(format!("upload error: {}", e)));
                        }
                    }
                }
                structured_result_with_text(&json!({"status":"uploaded"}), None)
            }
            "send_draft" => {
                let message_id = args.get("message_id").and_then(|v| v.as_str()).ok_or(
                    ConnectorError::InvalidParams("message_id is required".to_string()),
                )?;
                let token = self.access_token().await?;
                let client = Graph::new_async(&token);
                client
                    .v1()
                    .me()
                    .message(message_id)
                    .send()
                    .send()
                    .await
                    .map_err(|e| ConnectorError::Other(format!("graph send draft error: {}", e)))?;
                structured_result_with_text(&json!({"status":"sent"}), None)
            }
            "auth_start" => {
                let tenant = args.get("tenant_id").and_then(|v| v.as_str()).unwrap_or("");
                let client_id = args.get("client_id").and_then(|v| v.as_str()).ok_or(
                    ConnectorError::InvalidParams("client_id is required".to_string()),
                )?;
                let scopes = args
                    .get("scopes")
                    .and_then(|v| v.as_str())
                    .unwrap_or("offline_access Mail.Read Calendars.Read Files.Read");
                let start = oauth::ms_device_authorize(tenant, client_id, scopes).await?;
                let text = serde_json::to_string(&start)?;
                structured_result_with_text(&start, Some(text))
            }
            "auth_poll" => {
                let tenant = args.get("tenant_id").and_then(|v| v.as_str()).unwrap_or("");
                let client_id = args.get("client_id").and_then(|v| v.as_str()).ok_or(
                    ConnectorError::InvalidParams("client_id is required".to_string()),
                )?;
                let device_code = args.get("device_code").and_then(|v| v.as_str()).ok_or(
                    ConnectorError::InvalidParams("device_code is required".to_string()),
                )?;
                let poll = oauth::ms_device_poll(tenant, client_id, device_code).await?;
                let persist = crate::oauth_client::should_persist_tokens();
                if let (oauth::DevicePoll::Granted(tokens), true) = (&poll, persist) {
                    let mut own = self.auth.lock().await;
                    let mut auth = own.clone();
                    oauth::apply_tokens(&mut auth, tokens);
                    // A refresh needs the app and tenant that this login was made with.
                    auth.insert("client_id".to_string(), client_id.to_string());
                    if !tenant.is_empty() {
                        auth.insert("tenant_id".to_string(), tenant.to_string());
                    }
                    let _ = self.store.save(self.name(), &auth);
                    if has_login(&own) {
                        *own = auth;
                    }
                }
                let text = serde_json::to_string(&poll)?;
                structured_result_with_text(&poll, Some(text))
            }
            _ => Err(ConnectorError::ToolNotFound),
        }
    }

    async fn get_auth_details(&self) -> Result<AuthDetails, ConnectorError> {
        Ok(self.auth.lock().await.clone())
    }

    async fn set_auth_details(&mut self, details: AuthDetails) -> Result<(), ConnectorError> {
        *self.auth.get_mut() = details;
        Ok(())
    }

    async fn test_auth(&self) -> Result<(), ConnectorError> {
        // For now, require some hint of config to mark ready; else needs_auth.
        let stored = self.store.load(self.name()).unwrap_or_default();
        if has_login(&stored) || has_login(&*self.auth.lock().await) {
            return Ok(());
        }
        Err(ConnectorError::Authentication(
            "Microsoft Graph auth not configured".to_string(),
        ))
    }

    fn config_schema(&self) -> ConnectorConfigSchema {
        ConnectorConfigSchema {
            fields: vec![
                Field {
                    name: "tenant_id".to_string(),
                    label: "Tenant ID".to_string(),
                    field_type: FieldType::Text,
                    required: false,
                    description: Some("Azure Entra tenant ID (optional for common).".to_string()),
                    options: None,
                },
                Field {
                    name: "client_id".to_string(),
                    label: "Client ID".to_string(),
                    field_type: FieldType::Text,
                    required: false,
                    description: Some("App registration client ID.".to_string()),
                    options: None,
                },
                Field {
                    name: "client_secret".to_string(),
                    label: "Client Secret".to_string(),
                    field_type: FieldType::Secret,
                    required: false,
                    description: Some("Required for client credentials flow.".to_string()),
                    options: None,
                },
                Field {
                    name: "auth_method".to_string(),
                    label: "Auth Method".to_string(),
                    field_type: FieldType::Select {
                        options: vec![
                            "device_code".to_string(),
                            "pkce".to_string(),
                            "client_credentials".to_string(),
                        ],
                    },
                    required: false,
                    description: Some("Choose the OAuth flow for local dev or server.".to_string()),
                    options: None,
                },
                Field {
                    name: "scopes".to_string(),
                    label: "Scopes".to_string(),
                    field_type: FieldType::Text,
                    required: false,
                    description: Some(
                        "Space-separated scopes, e.g. Mail.Read Calendars.Read Files.Read"
                            .to_string(),
                    ),
                    options: None,
                },
            ],
        }
    }
}

#[cfg(test)]
mod oauth_tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    /// A token endpoint: refresh token `<who>` answers access token `<who>-new`.
    async fn serve_tokens() -> (String, Arc<AtomicUsize>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let count = Arc::new(AtomicUsize::new(0));
        let served = count.clone();
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                served.fetch_add(1, Ordering::SeqCst);
                let mut request = String::new();
                let mut buffer = [0u8; 4096];
                // The refresh token is the form's last field, and ends in a dot.
                while !request.ends_with('.') {
                    match stream.read(&mut buffer).await {
                        Ok(n) if n > 0 => request.push_str(&String::from_utf8_lossy(&buffer[..n])),
                        _ => break,
                    }
                }
                let who = request.rsplit("refresh_token=").next().unwrap();
                let body = json!({"access_token": format!("{who}new"), "refresh_token": who,
                    "expires_in": 3600})
                .to_string();
                let answer = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(answer.as_bytes()).await;
            }
        });
        (url, count)
    }

    fn login(who: &str) -> AuthDetails {
        [
            ("access_token", "spent"),
            ("refresh_token", who),
            ("expires_at", "1"),
            ("client_id", "client"),
        ]
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .into_iter()
        .collect()
    }

    struct Dir(std::path::PathBuf);

    impl Dir {
        fn new() -> Self {
            static N: AtomicUsize = AtomicUsize::new(0);
            let n = N.fetch_add(1, Ordering::SeqCst);
            let dir = std::env::temp_dir().join(format!("rzn-graph-{}-{n}", std::process::id()));
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }

        fn store(&self) -> FileAuthStore {
            FileAuthStore::at(self.0.join("auth.json"))
        }

        fn token(&self, key: &str) -> Option<String> {
            self.store().load(key)?.get("access_token").cloned()
        }

        fn connector(&self, authority: &str, auth: AuthDetails) -> GraphConnector {
            GraphConnector {
                auth: tokio::sync::Mutex::new(auth),
                store: self.store(),
                authority: authority.to_string(),
            }
        }
    }

    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[tokio::test]
    async fn an_expired_stored_login_is_refreshed_once_and_saved() {
        let (url, count) = serve_tokens().await;
        let dir = Dir::new();
        let store = dir.store();
        store.save("microsoft-graph", &login("stored.")).unwrap();
        let graph = dir.connector(&url, AuthDetails::new());
        let (a, b) = tokio::join!(graph.access_token(), graph.access_token());
        assert_eq!(
            (a.unwrap(), b.unwrap()),
            ("stored.new".into(), "stored.new".into())
        );
        assert_eq!(count.load(Ordering::SeqCst), 1);
        assert_eq!(dir.token("microsoft-graph").unwrap(), "stored.new");
    }

    #[tokio::test]
    async fn two_processes_with_the_same_expired_login_send_one_refresh() {
        let (url, count) = serve_tokens().await;
        let dir = Dir::new();
        let store = dir.store();
        store
            .save("microsoft-graph::work", &login("work."))
            .unwrap();
        let (one, other) = (
            dir.connector(&url, login("work.")),
            dir.connector(&url, login("work.")),
        );
        let (a, b) = tokio::join!(one.access_token(), other.access_token());
        assert_eq!(
            (a.unwrap(), b.unwrap()),
            ("work.new".into(), "work.new".into())
        );
        assert_eq!(count.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn a_named_profile_does_not_use_or_overwrite_the_default_account() {
        let (url, count) = serve_tokens().await;
        let dir = Dir::new();
        let store = dir.store();
        store.save("microsoft-graph", &login("default.")).unwrap();
        store
            .save("microsoft-graph::work", &login("work."))
            .unwrap();
        let graph = dir.connector(&url, login("work."));
        for _ in 0..2 {
            assert_eq!(graph.access_token().await.unwrap(), "work.new");
        }
        assert_eq!(count.load(Ordering::SeqCst), 1);
        assert_eq!(dir.token("microsoft-graph::work").unwrap(), "work.new");
        assert_eq!(dir.token("microsoft-graph").unwrap(), "spent");
    }

    #[tokio::test]
    async fn a_login_the_store_does_not_hold_stays_out_of_it() {
        let (url, count) = serve_tokens().await;
        let dir = Dir::new();
        let graph = dir.connector(&url, login("host."));
        for _ in 0..2 {
            assert_eq!(graph.access_token().await.unwrap(), "host.new");
        }
        assert_eq!(count.load(Ordering::SeqCst), 1);
        assert!(dir.store().list_providers().is_empty());
    }
}
