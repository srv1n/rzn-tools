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
) -> Result<OAuthTokens, ConnectorError> {
    let url = format!(
        "https://login.microsoftonline.com/{}/oauth2/v2.0/token",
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
    if !status.is_success() {
        return Err(ConnectorError::Authentication(format!(
            "poll failed: {}",
            v
        )));
    }
    Ok(OAuthTokens {
        access_token: v["access_token"].as_str().unwrap_or_default().to_string(),
        refresh_token: v
            .get("refresh_token")
            .and_then(|s| s.as_str())
            .map(|s| s.to_string()),
        expires_in: v.get("expires_in").and_then(|i| i.as_i64()),
        scope: v
            .get("scope")
            .and_then(|s| s.as_str())
            .map(|s| s.to_string()),
        token_type: v
            .get("token_type")
            .and_then(|s| s.as_str())
            .map(|s| s.to_string()),
    })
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
) -> Result<OAuthTokens, ConnectorError> {
    let url = "https://oauth2.googleapis.com/token";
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
    if !status.is_success() {
        return Err(ConnectorError::Authentication(format!(
            "poll failed: {}",
            v
        )));
    }
    Ok(OAuthTokens {
        access_token: v["access_token"].as_str().unwrap_or_default().to_string(),
        refresh_token: v
            .get("refresh_token")
            .and_then(|s| s.as_str())
            .map(|s| s.to_string()),
        expires_in: v.get("expires_in").and_then(|i| i.as_i64()),
        scope: v
            .get("scope")
            .and_then(|s| s.as_str())
            .map(|s| s.to_string()),
        token_type: v
            .get("token_type")
            .and_then(|s| s.as_str())
            .map(|s| s.to_string()),
    })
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
    Ok(OAuthTokens {
        access_token: v["access_token"].as_str().unwrap_or_default().to_string(),
        refresh_token: v
            .get("refresh_token")
            .and_then(|s| s.as_str())
            .map(|s| s.to_string()),
        expires_in: v.get("expires_in").and_then(|i| i.as_i64()),
        scope: v
            .get("scope")
            .and_then(|s| s.as_str())
            .map(|s| s.to_string()),
        token_type: v
            .get("token_type")
            .and_then(|s| s.as_str())
            .map(|s| s.to_string()),
    })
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
    Ok(OAuthTokens {
        access_token: v["access_token"].as_str().unwrap_or_default().to_string(),
        refresh_token: v
            .get("refresh_token")
            .and_then(|s| s.as_str())
            .map(|s| s.to_string()),
        expires_in: v.get("expires_in").and_then(|i| i.as_i64()),
        scope: v
            .get("scope")
            .and_then(|s| s.as_str())
            .map(|s| s.to_string()),
        token_type: v
            .get("token_type")
            .and_then(|s| s.as_str())
            .map(|s| s.to_string()),
    })
}
