use serde::{Deserialize, Serialize};

use crate::error::ConnectorError;
use crate::http::Egress;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DeviceAuthStart {
    pub device_code: String,
    pub user_code: String,
    pub verification_uri: String,
    pub verification_uri_complete: Option<String>,
    pub expires_in: i64,
    pub interval: Option<i64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OAuthTokens {
    pub access_token: String,
    pub refresh_token: Option<String>,
    pub expires_in: Option<i64>,
    pub scope: Option<String>,
    pub token_type: Option<String>,
}

/// What one poll of a device sign-in found.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum DevicePoll {
    Granted(OAuthTokens),
    /// Not approved yet: poll again after the interval.
    Pending,
    /// Poll again, 5 seconds slower from now on.
    SlowDown,
    Denied,
    /// The code is too old: start again.
    Expired,
}

fn parse_device_poll(ok: bool, answer: &serde_json::Value) -> Result<DevicePoll, ConnectorError> {
    if ok {
        return parse_tokens(answer).map(DevicePoll::Granted);
    }
    match answer.get("error").and_then(|e| e.as_str()) {
        Some("authorization_pending") => Ok(DevicePoll::Pending),
        Some("slow_down") => Ok(DevicePoll::SlowDown),
        // Microsoft has its own word for it.
        Some("access_denied" | "authorization_declined") => Ok(DevicePoll::Denied),
        Some("expired_token") => Ok(DevicePoll::Expired),
        _ => Err(ConnectorError::Authentication(format!(
            "poll failed: {answer}"
        ))),
    }
}

/// The tokens in a token endpoint's successful answer. One without an access token is an error, or
/// an empty token would be stored as a good one. The answer itself can hold secrets.
fn parse_tokens(answer: &serde_json::Value) -> Result<OAuthTokens, ConnectorError> {
    let text = |name: &str| answer.get(name)?.as_str().map(str::to_string);
    let access_token = text("access_token").filter(|token| !token.trim().is_empty());
    Ok(OAuthTokens {
        access_token: access_token.ok_or_else(|| {
            ConnectorError::Authentication("the token answer has no access_token".to_string())
        })?,
        refresh_token: text("refresh_token"),
        expires_in: answer.get("expires_in").and_then(|i| i.as_i64()),
        scope: text("scope"),
        token_type: text("token_type"),
    })
}

pub async fn ms_device_authorize(
    tenant_id: &str,
    client_id: &str,
    scopes: &str,
) -> Result<DeviceAuthStart, ConnectorError> {
    let url = format!(
        "https://login.microsoftonline.com/{}/oauth2/v2.0/devicecode",
        if tenant_id.is_empty() {
            "common"
        } else {
            tenant_id
        }
    );
    let body = [
        ("client_id", client_id.to_string()),
        ("scope", scopes.to_string()),
    ];
    let resp = Egress::default()
        .client(|b| b)?
        .post(url)
        .form(&body)
        .send()
        .await
        .map_err(ConnectorError::HttpRequest)?;
    let status = resp.status();
    let v = resp
        .json::<serde_json::Value>()
        .await
        .map_err(|e| ConnectorError::Other(e.to_string()))?;
    if !status.is_success() {
        return Err(ConnectorError::Authentication(format!(
            "device authorize failed: {}",
            v
        )));
    }
    Ok(DeviceAuthStart {
        device_code: v["device_code"].as_str().unwrap_or_default().to_string(),
        user_code: v["user_code"].as_str().unwrap_or_default().to_string(),
        verification_uri: v["verification_uri"]
            .as_str()
            .unwrap_or_default()
            .to_string(),
        verification_uri_complete: v
            .get("verification_uri_complete")
            .and_then(|s| s.as_str())
            .map(|s| s.to_string()),
        expires_in: v["expires_in"].as_i64().unwrap_or(900),
        interval: v.get("interval").and_then(|i| i.as_i64()),
    })
}

pub async fn ms_device_poll(
    tenant_id: &str,
    client_id: &str,
    device_code: &str,
) -> Result<DevicePoll, ConnectorError> {
    ms_device_poll_at(MS_AUTHORITY, tenant_id, client_id, device_code).await
}

async fn ms_device_poll_at(
    authority: &str,
    tenant_id: &str,
    client_id: &str,
    device_code: &str,
) -> Result<DevicePoll, ConnectorError> {
    let url = format!(
        "{authority}/{}/oauth2/v2.0/token",
        if tenant_id.is_empty() {
            "common"
        } else {
            tenant_id
        }
    );
    let body = [
        (
            "grant_type",
            "urn:ietf:params:oauth:grant-type:device_code".to_string(),
        ),
        ("client_id", client_id.to_string()),
        ("device_code", device_code.to_string()),
    ];
    let resp = Egress::default()
        .client(|b| b)?
        .post(url)
        .form(&body)
        .send()
        .await
        .map_err(ConnectorError::HttpRequest)?;
    let status = resp.status();
    let v = resp
        .json::<serde_json::Value>()
        .await
        .map_err(|e| ConnectorError::Other(e.to_string()))?;
    parse_device_poll(status.is_success(), &v)
}

pub async fn google_device_authorize(
    client_id: &str,
    scopes: &str,
) -> Result<DeviceAuthStart, ConnectorError> {
    let url = "https://oauth2.googleapis.com/device/code";
    let body = [
        ("client_id", client_id.to_string()),
        ("scope", scopes.to_string()),
    ];
    let resp = Egress::default()
        .client(|b| b)?
        .post(url)
        .form(&body)
        .send()
        .await
        .map_err(ConnectorError::HttpRequest)?;
    let status = resp.status();
    let v = resp
        .json::<serde_json::Value>()
        .await
        .map_err(|e| ConnectorError::Other(e.to_string()))?;
    if !status.is_success() {
        return Err(ConnectorError::Authentication(format!(
            "device authorize failed: {}",
            v
        )));
    }
    Ok(DeviceAuthStart {
        device_code: v["device_code"].as_str().unwrap_or_default().to_string(),
        user_code: v["user_code"].as_str().unwrap_or_default().to_string(),
        verification_uri: v["verification_url"]
            .as_str()
            .or_else(|| v["verification_uri"].as_str())
            .unwrap_or_default()
            .to_string(),
        verification_uri_complete: v
            .get("verification_url_complete")
            .or_else(|| v.get("verification_uri_complete"))
            .and_then(|s| s.as_str())
            .map(|s| s.to_string()),
        expires_in: v["expires_in"].as_i64().unwrap_or(1800),
        interval: v.get("interval").and_then(|i| i.as_i64()),
    })
}

pub async fn google_device_poll(
    client_id: &str,
    client_secret: Option<&str>,
    device_code: &str,
) -> Result<DevicePoll, ConnectorError> {
    google_device_poll_at(GOOGLE_TOKEN_URL, client_id, client_secret, device_code).await
}

async fn google_device_poll_at(
    url: &str,
    client_id: &str,
    client_secret: Option<&str>,
    device_code: &str,
) -> Result<DevicePoll, ConnectorError> {
    let mut body = vec![
        (
            "grant_type",
            "urn:ietf:params:oauth:grant-type:device_code".to_string(),
        ),
        ("client_id", client_id.to_string()),
        ("device_code", device_code.to_string()),
    ];
    if let Some(cs) = client_secret {
        if !cs.is_empty() {
            body.push(("client_secret", cs.to_string()));
        }
    }
    let resp = Egress::default()
        .client(|b| b)?
        .post(url)
        .form(&body)
        .send()
        .await
        .map_err(ConnectorError::HttpRequest)?;
    let status = resp.status();
    let v = resp
        .json::<serde_json::Value>()
        .await
        .map_err(|e| ConnectorError::Other(e.to_string()))?;
    parse_device_poll(status.is_success(), &v)
}
use std::collections::HashMap;
fn now_epoch() -> i64 {
    chrono::Utc::now().timestamp()
}

pub(crate) const MS_AUTHORITY: &str = "https://login.microsoftonline.com";

/// Puts new tokens in `auth`, with the time to refresh them.
pub(crate) fn apply_tokens(auth: &mut HashMap<String, String>, tokens: &OAuthTokens) {
    auth.insert("access_token".to_string(), tokens.access_token.clone());
    if let Some(refresh_token) = tokens.refresh_token.clone() {
        auth.insert("refresh_token".to_string(), refresh_token);
    }
    if let Some(ex) = tokens.expires_in {
        let expires_at = now_epoch() + ex - 60;
        auth.insert("expires_in".to_string(), ex.to_string());
        auth.insert("expires_at".to_string(), expires_at.to_string());
    }
}

/// The access token in `auth`, unless it has expired.
pub(crate) fn live_ms_access(auth: &HashMap<String, String>) -> Option<&String> {
    let expires_at = auth.get("expires_at")?.parse::<i64>().unwrap_or(0);
    auth.get("access_token")
        .filter(|_| expires_at > now_epoch())
}

/// The access token in `auth`, refreshed first when it has expired.
pub async fn ensure_ms_access(
    auth: &mut HashMap<String, String>,
) -> Result<String, ConnectorError> {
    ensure_ms_access_at(MS_AUTHORITY, auth).await
}

pub(crate) async fn ensure_ms_access_at(
    authority: &str,
    auth: &mut HashMap<String, String>,
) -> Result<String, ConnectorError> {
    if let Some(token) = live_ms_access(auth) {
        return Ok(token.clone());
    }
    let refresh_token = auth
        .get("refresh_token")
        .ok_or_else(|| ConnectorError::Authentication("Missing refresh_token".to_string()))?;
    let client_id = auth.get("client_id").ok_or_else(|| {
        ConnectorError::Authentication("Missing client_id for refresh".to_string())
    })?;
    let tenant_id = auth.get("tenant_id").map_or("common", String::as_str);
    let client_secret = auth.get("client_secret").map(String::as_str);
    let tokens = ms_refresh_token_at(
        authority,
        tenant_id,
        client_id,
        client_secret,
        refresh_token,
    )
    .await?;
    apply_tokens(auth, &tokens);
    Ok(tokens.access_token)
}

pub async fn ms_refresh_token(
    tenant_id: &str,
    client_id: &str,
    client_secret: Option<&str>,
    refresh_token: &str,
) -> Result<OAuthTokens, ConnectorError> {
    ms_refresh_token_at(
        MS_AUTHORITY,
        tenant_id,
        client_id,
        client_secret,
        refresh_token,
    )
    .await
}

async fn ms_refresh_token_at(
    authority: &str,
    tenant_id: &str,
    client_id: &str,
    client_secret: Option<&str>,
    refresh_token: &str,
) -> Result<OAuthTokens, ConnectorError> {
    let url = format!(
        "{authority}/{}/oauth2/v2.0/token",
        if tenant_id.is_empty() {
            "common"
        } else {
            tenant_id
        }
    );
    let mut body = vec![
        ("grant_type", "refresh_token".to_string()),
        ("client_id", client_id.to_string()),
        ("refresh_token", refresh_token.to_string()),
    ];
    if let Some(s) = client_secret {
        if !s.is_empty() {
            body.push(("client_secret", s.to_string()));
        }
    }
    let resp = Egress::default()
        .client(|b| b)?
        .post(url)
        .form(&body)
        .send()
        .await
        .map_err(ConnectorError::HttpRequest)?;
    let status = resp.status();
    let v = resp
        .json::<serde_json::Value>()
        .await
        .map_err(|e| ConnectorError::Other(e.to_string()))?;
    if !status.is_success() {
        return Err(ConnectorError::Authentication(format!(
            "refresh failed: {}",
            v
        )));
    }
    parse_tokens(&v)
}

pub(crate) const GOOGLE_TOKEN_URL: &str = "https://oauth2.googleapis.com/token";

pub async fn google_refresh_token(
    client_id: &str,
    client_secret: Option<&str>,
    refresh_token: &str,
) -> Result<OAuthTokens, ConnectorError> {
    google_refresh_token_at(GOOGLE_TOKEN_URL, client_id, client_secret, refresh_token).await
}

pub(crate) async fn google_refresh_token_at(
    url: &str,
    client_id: &str,
    client_secret: Option<&str>,
    refresh_token: &str,
) -> Result<OAuthTokens, ConnectorError> {
    let mut body = vec![
        ("grant_type", "refresh_token".to_string()),
        ("client_id", client_id.to_string()),
        ("refresh_token", refresh_token.to_string()),
    ];
    if let Some(cs) = client_secret {
        if !cs.is_empty() {
            body.push(("client_secret", cs.to_string()));
        }
    }
    let resp = Egress::default()
        .client(|b| b)?
        .post(url)
        .form(&body)
        .send()
        .await
        .map_err(ConnectorError::HttpRequest)?;
    let status = resp.status();
    let v = resp
        .json::<serde_json::Value>()
        .await
        .map_err(|e| ConnectorError::Other(e.to_string()))?;
    if !status.is_success() {
        return Err(ConnectorError::Authentication(format!(
            "refresh failed: {}",
            v
        )));
    }
    parse_tokens(&v)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    async fn serve(status: &'static str, body: &'static str) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let mut request = String::new();
                let mut buffer = [0u8; 4096];
                // Every form here ends in this value.
                while !request.ends_with("last") {
                    match stream.read(&mut buffer).await {
                        Ok(n) if n > 0 => request.push_str(&String::from_utf8_lossy(&buffer[..n])),
                        _ => break,
                    }
                }
                let answer = format!(
                    "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(answer.as_bytes()).await;
            }
        });
        url
    }

    fn granted(poll: Result<DevicePoll, ConnectorError>) -> Result<OAuthTokens, ConnectorError> {
        poll.map(|poll| match poll {
            DevicePoll::Granted(tokens) => tokens,
            other => panic!("{other:?}"),
        })
    }

    #[tokio::test]
    async fn a_device_poll_says_whether_to_ask_again() {
        for (error, status) in [
            (r#"{"error":"authorization_pending"}"#, Some("pending")),
            (r#"{"error":"slow_down"}"#, Some("slow_down")),
            (r#"{"error":"access_denied"}"#, Some("denied")),
            (r#"{"error":"authorization_declined"}"#, Some("denied")),
            (r#"{"error":"expired_token"}"#, Some("expired")),
            (r#"{"error":"invalid_client"}"#, None),
            ("{}", None),
        ] {
            let url = serve("400 Bad Request", error).await;
            for poll in [
                ms_device_poll_at(&url, "", "client", "last").await,
                google_device_poll_at(&url, "client", None, "last").await,
            ] {
                match status {
                    Some(status) => {
                        let answer = serde_json::to_value(poll.unwrap()).unwrap();
                        assert_eq!(answer, serde_json::json!({ "status": status }));
                    }
                    None => assert!(matches!(poll, Err(ConnectorError::Authentication(_)))),
                }
            }
        }
        // A granted answer keeps its token fields beside the status.
        let url = serve("200 OK", r#"{"access_token":"good"}"#).await;
        let poll = ms_device_poll_at(&url, "", "client", "last").await.unwrap();
        let answer = serde_json::to_value(poll).unwrap();
        assert_eq!(answer["status"], "granted");
        assert_eq!(answer["access_token"], "good");
    }

    async fn all_four(url: &str) -> [Result<OAuthTokens, ConnectorError>; 4] {
        [
            granted(ms_device_poll_at(url, "", "client", "last").await),
            ms_refresh_token_at(url, "", "client", None, "last").await,
            granted(google_device_poll_at(url, "client", None, "last").await),
            google_refresh_token_at(url, "client", None, "last").await,
        ]
    }

    #[tokio::test]
    async fn a_token_answer_without_an_access_token_is_an_error() {
        for body in [
            r#"{"refresh_token":"s3cret","expires_in":3600}"#,
            r#"{"access_token":"","refresh_token":"s3cret","expires_in":3600}"#,
        ] {
            for answer in all_four(&serve("200 OK", body).await).await {
                let error = answer.unwrap_err();
                assert!(
                    matches!(error, ConnectorError::Authentication(_)),
                    "{error}"
                );
                assert!(error.to_string().contains("access_token"), "{error}");
                assert!(!error.to_string().contains("s3cret"), "{error}");
            }
        }
        let url = serve("200 OK", r#"{"access_token":"good","expires_in":3600}"#).await;
        for answer in all_four(&url).await {
            assert_eq!(answer.unwrap().access_token, "good");
        }
    }
}
