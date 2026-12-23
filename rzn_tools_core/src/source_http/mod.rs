//! `SourceHttp`: the one HTTP client a kit connector uses (connector-kit spec 3.1). It is the web
//! connector's pacing (`pace`) promoted, plus typed failures and a replay transport.
//!
//! - The host hands the token per call; the client puts it on the request and never keeps it.
//! - Requests are paced per host and credential, at the kind's declared rate.
//! - A 429 is honoured once when its `Retry-After` is at most 30 s; otherwise it is answered as
//!   `rate_limited` with `retry_after_s`, and the platform waits. The connector never sleeps or
//!   retries.
//! - 401 is `auth_failed`, 404 and 410 are `gone`, other 4xx `permanent`, 5xx and transport
//!   errors `transient`.
//! - Tests replay recorded exchanges ([`Recording`]); with `RZN_RECORD=<dir>` a live client
//!   writes scrubbed exchanges to `<dir>/http.json`.

pub mod pace;
mod replay;

pub use replay::{fixture_problems, scrub, Exchange, Recording};

use crate::error::ConnectorError;
use crate::http::HttpClient;
use crate::item::{GetError, GetErrorClass, Item, ItemsPage, Listing, RateHint, StopReason};
use reqwest::header::{HeaderMap, HeaderValue, AUTHORIZATION};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// `GetError.code` of a key the source no longer has (404, 410, or the source's own "not found").
pub const GONE: &str = "gone";
/// `GetError.code` of a refused credential (D-115): the connection needs the user again.
pub const AUTH_FAILED: &str = "auth_failed";

enum Transport {
    Live {
        client: HttpClient,
        record: Option<Arc<Mutex<Recording>>>,
        record_dir: Option<PathBuf>,
    },
    Replay(Arc<Mutex<Recording>>),
}

pub struct SourceHttp {
    transport: Transport,
    gap: Duration,
    /// The `Authorization` scheme the token goes under: `Bearer`, or `Bot` for Discord.
    scheme: &'static str,
}

/// One answered request.
#[derive(Debug, Clone)]
pub struct Answer {
    pub status: u16,
    pub body: Vec<u8>,
    pub retry_after: Option<u64>,
}

/// A request that gave no value: the typed failure, and the number the provider's own error body
/// gives as its `code`. A 404 without one may come from anything on the way to the provider.
#[derive(Debug)]
pub struct Refused {
    pub error: GetError,
    pub code: Option<i64>,
}

impl From<GetError> for Refused {
    fn from(error: GetError) -> Self {
        Self { error, code: None }
    }
}

impl SourceHttp {
    /// A live client paced at `rate` (one request per `60 / requests_per_minute` s per
    /// credential; the web gap when no rate is declared).
    pub fn live(client: HttpClient, rate: Option<RateHint>) -> Self {
        let record_dir = std::env::var_os("RZN_RECORD").map(PathBuf::from);
        let record = record_dir
            .as_ref()
            .map(|_| Arc::new(Mutex::new(Recording::new(now_unix(), Vec::new()))));
        Self {
            transport: Transport::Live {
                client,
                record,
                record_dir,
            },
            gap: gap_for(rate),
            scheme: "Bearer",
        }
    }

    /// Sends the token as `Authorization: <scheme> <token>` instead of `Bearer`.
    pub fn with_scheme(mut self, scheme: &'static str) -> Self {
        self.scheme = scheme;
        self
    }

    /// Answers from `recording` only; no network, no credentials.
    pub fn replay(recording: Recording) -> Self {
        Self {
            transport: Transport::Replay(Arc::new(Mutex::new(recording))),
            gap: Duration::ZERO,
            scheme: "Bearer",
        }
    }

    /// Unix seconds now: the recording's time under replay, so fixtures are deterministic.
    pub fn now_unix(&self) -> f64 {
        match &self.transport {
            Transport::Live { .. } => now_unix(),
            Transport::Replay(recording) => lock(recording).recorded_at,
        }
    }

    /// GET `url?query` with `token` as a bearer, typed per the module rules. A 2xx answer's body
    /// is returned as JSON.
    pub async fn get_json(
        &self,
        url: &str,
        query: &[(&str, String)],
        token: Option<&str>,
    ) -> Result<Value, GetError> {
        self.ask_json(url, query, token)
            .await
            .map_err(|refused| refused.error)
    }

    /// [`Self::get_json`], with the provider's own error code beside a failure.
    pub async fn ask_json(
        &self,
        url: &str,
        query: &[(&str, String)],
        token: Option<&str>,
    ) -> Result<Value, Refused> {
        let mut honoured = false;
        loop {
            let answer = self.send(url, query, token).await?;
            match answer.status {
                200..=299 => {
                    return serde_json::from_slice(&answer.body).map_err(|e| {
                        failure(
                            GetErrorClass::Transient,
                            None,
                            format!("{url}: not JSON: {e}"),
                        )
                        .into()
                    })
                }
                429 => match answer.retry_after {
                    Some(after) if !honoured && Duration::from_secs(after) <= pace::MAX_WAIT => {
                        honoured = true;
                        if matches!(self.transport, Transport::Live { .. }) {
                            tokio::time::sleep(Duration::from_secs(after)).await;
                        }
                    }
                    after => {
                        return Err(GetError {
                            class: GetErrorClass::RateLimited,
                            retry_after_s: Some(after.unwrap_or(60)),
                            code: Some("rate_limited".into()),
                            message: Some(format!("{url} answered 429")),
                        }
                        .into())
                    }
                },
                status => {
                    let body = serde_json::from_slice::<Value>(&answer.body).ok();
                    return Err(Refused {
                        error: status_error(url, status),
                        code: body.and_then(|b| b.get("code").and_then(Value::as_i64)),
                    });
                }
            }
        }
    }

    async fn send(
        &self,
        url: &str,
        query: &[(&str, String)],
        token: Option<&str>,
    ) -> Result<Answer, GetError> {
        match &self.transport {
            Transport::Replay(recording) => {
                lock(recording).answer("GET", url, query).ok_or_else(|| {
                    failure(
                        GetErrorClass::Permanent,
                        Some("not_recorded"),
                        format!("no recorded answer for GET {url} {query:?}"),
                    )
                })
            }
            Transport::Live {
                client,
                record,
                record_dir,
            } => {
                let full = url::Url::parse_with_params(url, query)
                    .map_err(|e| failure(GetErrorClass::Permanent, None, format!("{url}: {e}")))?;
                let mut headers = HeaderMap::new();
                if let Some(token) = token {
                    let value = HeaderValue::from_str(&format!("{} {token}", self.scheme))
                        .map_err(|_| {
                            failure(
                                GetErrorClass::Permanent,
                                Some(AUTH_FAILED),
                                "token is not a header value".into(),
                            )
                        })?;
                    headers.insert(AUTHORIZATION, value);
                }
                let lane = token.map(lane_of);
                let fetched = pace::get_in_slot(
                    client,
                    full.as_str(),
                    &headers,
                    &pace::Validators::default(),
                    self.gap,
                    0,
                    lane.as_deref(),
                )
                .await
                .map_err(|e: ConnectorError| {
                    failure(GetErrorClass::Transient, None, e.to_string())
                })?;
                let answer = Answer {
                    status: fetched.status.as_u16(),
                    body: fetched.body,
                    retry_after: fetched.retry_after,
                };
                if let (Some(record), Some(dir)) = (record, record_dir) {
                    let mut recording = lock(record);
                    recording.push("GET", url, query, &answer);
                    if let Err(error) = recording.write(dir) {
                        tracing::warn!(%error, "RZN_RECORD: could not write the recording");
                    }
                }
                Ok(answer)
            }
        }
    }
}

fn lock(recording: &Mutex<Recording>) -> std::sync::MutexGuard<'_, Recording> {
    recording
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn now_unix() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

fn gap_for(rate: Option<RateHint>) -> Duration {
    match rate {
        Some(rate) if rate.requests_per_minute > 0 => {
            Duration::from_millis(60_000 / u64::from(rate.requests_per_minute))
        }
        _ => pace::HOST_GAP,
    }
}

/// A short, stable name for a credential's pacing slot; never the token itself.
fn lane_of(token: &str) -> String {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    token.hash(&mut hasher);
    format!("{:016x}", hasher.finish())
}

pub fn failure(class: GetErrorClass, code: Option<&str>, message: String) -> GetError {
    GetError {
        class,
        retry_after_s: None,
        code: code.map(str::to_string),
        message: Some(message),
    }
}

fn status_error(url: &str, status: u16) -> GetError {
    let message = format!("{url} answered {status}");
    match status {
        401 => failure(GetErrorClass::Permanent, Some(AUTH_FAILED), message),
        404 | 410 => failure(GetErrorClass::Permanent, Some(GONE), message),
        400..=499 => failure(GetErrorClass::Permanent, None, message),
        _ => failure(GetErrorClass::Transient, None, message),
    }
}

/// Whether a failure says the key is gone at the source.
pub fn is_gone(error: &GetError) -> bool {
    error.code.as_deref() == Some(GONE)
}

/// The list an answer must hold, by the name to give when it does not. A success without it is not
/// an empty list: read as one, it would delete all that the list should have named.
pub fn listed<'v>(list: Option<&'v Value>, name: &str) -> Result<&'v [Value], GetError> {
    list.and_then(Value::as_array)
        .map(Vec::as_slice)
        .ok_or_else(|| {
            let message = format!("the answer holds no list of {name}");
            failure(GetErrorClass::Transient, Some("malformed_answer"), message)
        })
}

/// A read that hit its page bound, or lost its way to the next page, before it found anything of
/// the item. That is no proof that nothing is there.
pub fn cut_short(key: &str) -> GetError {
    failure(
        GetErrorClass::Permanent,
        Some("read_cut_short"),
        format!("{key}: not every page could be read, and those that were hold none of it"),
    )
}

/// The page that ends a listing on a provider failure, with what this call read before it:
/// `auth` for a refused credential, else `error` with the typed failure.
pub fn failed_page(items: Vec<Item>, listing: Listing, error: GetError) -> ItemsPage {
    if error.code.as_deref() == Some(AUTH_FAILED) {
        ItemsPage::stopped(items, listing, StopReason::Auth)
    } else {
        ItemsPage::failed(items, listing, error)
    }
}

/// The parts of a listing's scope (channels, folders) that it could not read whole, by id. Kept
/// in the cursor. One bad part never costs the others, and never reads as deleted: with any
/// here, the listing ends partial.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Unread(BTreeMap<String, GetError>);

impl Unread {
    /// Whether a failure is one part's own. A refused credential, a rate limit or an outage
    /// concerns the whole listing and ends it.
    pub fn is_part(error: &GetError) -> bool {
        error.class == GetErrorClass::Permanent && error.code.as_deref() != Some(AUTH_FAILED)
    }

    pub fn add(&mut self, part: &str, error: GetError) {
        tracing::warn!(part, %error, "a listing could not read part of its scope");
        self.0.entry(part.to_string()).or_insert(error);
    }

    /// The last page of a listing over `parts` parts: `exhausted` when all were read whole,
    /// `limit` when some were not, the first failure when none was.
    pub fn end(self, items: Vec<Item>, listing: Listing, parts: usize) -> ItemsPage {
        let unread = self.0.len();
        match self.0.into_values().next() {
            None => ItemsPage::new(items, None, listing),
            Some(error) if unread >= parts => failed_page(items, listing, error),
            Some(_) => ItemsPage::stopped(items, listing, StopReason::Limit),
        }
    }
}

/// A typed failure as a tool error, for a tool whose answer has no place for one.
pub fn into_connector_error(error: GetError) -> ConnectorError {
    match error.code.as_deref() {
        Some(AUTH_FAILED) => ConnectorError::Authentication(error.to_string()),
        _ => ConnectorError::Other(error.to_string()),
    }
}

/// A caller's own mistake in a list call (a foreign cursor, a missing scope). What the provider
/// refused is a page instead ([`failed_page`]).
pub fn bad_argument(error: GetError) -> ConnectorError {
    ConnectorError::InvalidParams(error.message.unwrap_or_default())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn recording(exchanges: Vec<Exchange>) -> Recording {
        Recording::new(1_700_000_000.0, exchanges)
    }

    fn exchange(status: u16, retry_after: Option<u64>, body: Value) -> Exchange {
        Exchange {
            method: "GET".into(),
            url: "https://api.example.com/x".into(),
            query: Default::default(),
            status,
            retry_after,
            body,
        }
    }

    #[tokio::test]
    async fn a_refusal_keeps_the_providers_own_code() {
        for (body, code) in [
            (
                json!({"message": "Unknown Channel", "code": 10003}),
                Some(10003),
            ),
            (json!({"code": "10003"}), None),
            (json!({}), None),
        ] {
            let http = SourceHttp::replay(recording(vec![exchange(404, None, body)]));
            let refused = http.ask_json("https://api.example.com/x", &[], None).await;
            let refused = refused.unwrap_err();
            assert!(is_gone(&refused.error));
            assert_eq!(refused.code, code);
        }
        assert!(listed(Some(&json!([])), "x").is_ok_and(<[Value]>::is_empty));
        for list in [None, Some(&Value::Null), Some(&json!({}))] {
            let error = listed(list, "x").unwrap_err();
            assert_eq!(error.class, GetErrorClass::Transient);
        }
    }

    #[tokio::test]
    async fn a_short_retry_after_is_honoured_once_and_a_long_one_is_returned() {
        let http = SourceHttp::replay(recording(vec![
            exchange(429, Some(2), json!({})),
            exchange(200, None, json!({"ok": true})),
        ]));
        let value = http.get_json("https://api.example.com/x", &[], None).await;
        assert_eq!(value.unwrap(), json!({"ok": true}));

        let http = SourceHttp::replay(recording(vec![exchange(429, Some(45), json!({}))]));
        let error = http
            .get_json("https://api.example.com/x", &[], None)
            .await
            .unwrap_err();
        assert_eq!(error.class, GetErrorClass::RateLimited);
        assert_eq!(error.retry_after_s, Some(45));

        let http = SourceHttp::replay(recording(vec![
            exchange(429, Some(1), json!({})),
            exchange(429, Some(1), json!({})),
        ]));
        let error = http
            .get_json("https://api.example.com/x", &[], None)
            .await
            .unwrap_err();
        assert_eq!(
            error.class,
            GetErrorClass::RateLimited,
            "honoured once only"
        );
    }

    #[tokio::test]
    async fn statuses_map_to_typed_failures() {
        for (status, class, code) in [
            (401, GetErrorClass::Permanent, Some(AUTH_FAILED)),
            (404, GetErrorClass::Permanent, Some(GONE)),
            (410, GetErrorClass::Permanent, Some(GONE)),
            (403, GetErrorClass::Permanent, None),
            (503, GetErrorClass::Transient, None),
        ] {
            let http = SourceHttp::replay(recording(vec![exchange(status, None, json!({}))]));
            let error = http
                .get_json("https://api.example.com/x", &[], None)
                .await
                .unwrap_err();
            assert_eq!(
                (error.class, error.code.as_deref()),
                (class, code),
                "{status}"
            );
        }
    }

    #[test]
    fn a_listing_ends_by_what_it_could_not_read() {
        let refused = || failure(GetErrorClass::Permanent, Some("not_in_channel"), "m".into());
        let auth = failure(GetErrorClass::Permanent, Some(AUTH_FAILED), "m".into());
        let outage = failure(GetErrorClass::Transient, None, "m".into());
        assert!(Unread::is_part(&refused()));
        assert!(!Unread::is_part(&auth) && !Unread::is_part(&outage));
        let end = |unread: &[&str], parts| {
            let mut all = Unread::default();
            unread.iter().for_each(|part| all.add(part, refused()));
            let page = all.end(Vec::new(), Listing::Full, parts);
            page.check().unwrap();
            page.stop_reason
        };
        assert_eq!(end(&[], 2), StopReason::Exhausted);
        assert_eq!(end(&["a", "a"], 2), StopReason::Limit);
        assert_eq!(end(&["a", "b"], 2), StopReason::Error);
        let page = failed_page(Vec::new(), Listing::Full, auth);
        page.check().unwrap();
        assert_eq!(page.stop_reason, StopReason::Auth);
    }

    #[test]
    fn the_gap_follows_the_declared_rate() {
        let rate = RateHint {
            requests_per_minute: 50,
            concurrency: 1,
        };
        assert_eq!(gap_for(Some(rate)), Duration::from_millis(1200));
        assert_eq!(gap_for(None), pace::HOST_GAP);
        assert_ne!(lane_of("a"), lane_of("b"));
    }
}
