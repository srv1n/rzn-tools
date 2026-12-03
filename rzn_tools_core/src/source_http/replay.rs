//! Recorded HTTP exchanges for connector fixtures (connector-kit spec 6.1): one `http.json` per
//! scenario directory, written by a live client under `RZN_RECORD`, scrubbed before it is
//! written, and replayed by [`super::SourceHttp::replay`].

use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;
use std::path::Path;
use std::sync::OnceLock;

/// Query parameters never recorded or matched.
const SECRET_PARAMS: [&str; 3] = ["token", "client_secret", "code"];
/// Object keys whose text names a person; the scrubber blanks them.
const NAME_KEYS: [&str; 12] = [
    "username",
    "global_name",
    "nick",
    "real_name",
    "real_name_normalized",
    "display_name",
    "display_name_normalized",
    "first_name",
    "last_name",
    "phone",
    "skype",
    "title",
];

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Exchange {
    pub method: String,
    /// The URL without its query.
    pub url: String,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub query: BTreeMap<String, String>,
    pub status: u16,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry_after: Option<u64>,
    /// JSON bodies as JSON; any other body as one string.
    pub body: Value,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Recording {
    /// Unix seconds when it was recorded: the replay's "now".
    pub recorded_at: f64,
    /// True for fixtures written by hand from the provider's documented shapes, not recorded.
    #[serde(default)]
    pub hand_built: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    pub exchanges: Vec<Exchange>,
    /// Which exchanges a replay has answered.
    #[serde(skip)]
    served: Vec<bool>,
}

fn matching_query(query: &[(&str, String)]) -> BTreeMap<String, String> {
    query
        .iter()
        .filter(|(name, _)| !SECRET_PARAMS.contains(name))
        .map(|(name, value)| (name.to_string(), value.clone()))
        .collect()
}

impl Recording {
    pub fn new(recorded_at: f64, exchanges: Vec<Exchange>) -> Self {
        Self {
            recorded_at,
            hand_built: false,
            note: None,
            exchanges,
            served: Vec::new(),
        }
    }

    /// Reads `<dir>/http.json`.
    pub fn read(dir: &Path) -> Result<Self, String> {
        let path = dir.join("http.json");
        let text =
            std::fs::read_to_string(&path).map_err(|e| format!("{}: {e}", path.display()))?;
        serde_json::from_str(&text).map_err(|e| format!("{}: {e}", path.display()))
    }

    pub fn write(&self, dir: &Path) -> std::io::Result<()> {
        std::fs::create_dir_all(dir)?;
        let text = serde_json::to_string_pretty(self).map_err(std::io::Error::other)?;
        std::fs::write(dir.join("http.json"), text + "\n")
    }

    /// The next unanswered exchange for this request, in recorded order; once all are
    /// answered, the last one again (a test may list the same page twice).
    pub(super) fn answer(
        &mut self,
        method: &str,
        url: &str,
        query: &[(&str, String)],
    ) -> Option<super::Answer> {
        let query = matching_query(query);
        self.served.resize(self.exchanges.len(), false);
        let matches: Vec<usize> = (0..self.exchanges.len())
            .filter(|&i| {
                let e = &self.exchanges[i];
                e.method == method && e.url == url && e.query == query
            })
            .collect();
        let index = matches
            .iter()
            .copied()
            .find(|&i| !self.served[i])
            .or_else(|| matches.last().copied())?;
        self.served[index] = true;
        let exchange = &self.exchanges[index];
        let body = match &exchange.body {
            Value::String(text) => text.clone().into_bytes(),
            other => serde_json::to_vec(other).unwrap_or_default(),
        };
        Some(super::Answer {
            status: exchange.status,
            body,
            retry_after: exchange.retry_after,
        })
    }

    pub(super) fn push(
        &mut self,
        method: &str,
        url: &str,
        query: &[(&str, String)],
        answer: &super::Answer,
    ) {
        let body = serde_json::from_slice(&answer.body)
            .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&answer.body).into_owned()));
        self.exchanges.push(Exchange {
            method: method.to_string(),
            url: url.to_string(),
            query: matching_query(query),
            status: answer.status,
            retry_after: answer.retry_after,
            body: scrub(body),
        });
    }
}

fn token_pattern() -> &'static Regex {
    static PATTERN: OnceLock<Regex> = OnceLock::new();
    PATTERN.get_or_init(|| {
        Regex::new(r"xox[a-z]-[A-Za-z0-9-]{6,}|xapp-[A-Za-z0-9-]{6,}|Bearer [A-Za-z0-9._~+/-]{8,}|Bot [A-Za-z0-9._-]{20,}|[MNO][A-Za-z0-9_-]{23,}\.[A-Za-z0-9_-]{6}\.[A-Za-z0-9_-]{27,}")
            .expect("token pattern")
    })
}

fn email_pattern() -> &'static Regex {
    static PATTERN: OnceLock<Regex> = OnceLock::new();
    PATTERN.get_or_init(|| {
        Regex::new(r"[A-Za-z0-9._%+-]+@([A-Za-z0-9.-]+\.[A-Za-z]{2,})").expect("email pattern")
    })
}

/// Fixture domains a scrubbed email may use.
fn fixture_domain(domain: &str) -> bool {
    matches!(domain, "example.com" | "example.org" | "example.net")
}

fn short_hash(text: &str) -> String {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    text.hash(&mut hasher);
    format!("{:08x}", hasher.finish() as u32)
}

fn scrub_text(text: &str) -> String {
    let text = token_pattern().replace_all(text, "REDACTED_TOKEN");
    email_pattern()
        .replace_all(&text, |caps: &regex::Captures<'_>| {
            if fixture_domain(&caps[1]) {
                caps[0].to_string()
            } else {
                format!("user-{}@example.com", short_hash(&caps[0]))
            }
        })
        .into_owned()
}

/// Removes tokens, emails and person names from a recorded body: tokens become
/// `REDACTED_TOKEN`, an email `user-<hash>@example.com` (the same email gives the same
/// replacement, so matching by email still works), a name field `Person <hash>`.
pub fn scrub(value: Value) -> Value {
    match value {
        Value::String(text) => Value::String(scrub_text(&text)),
        Value::Array(values) => Value::Array(values.into_iter().map(scrub).collect()),
        Value::Object(map) => Value::Object(
            map.into_iter()
                .map(|(key, value)| {
                    let value = match (&value, NAME_KEYS.contains(&key.as_str())) {
                        (Value::String(text), true) if !text.is_empty() => {
                            Value::String(format!("Person {}", short_hash(text)))
                        }
                        _ => scrub(value),
                    };
                    (key, value)
                })
                .collect(),
        ),
        other => other,
    }
}

/// What a committed fixture must not hold (conformance C9): a token, a bearer header, an
/// authorization header or an email outside the fixture domains.
pub fn fixture_problems(text: &str) -> Vec<String> {
    let mut problems: Vec<String> = token_pattern()
        .find_iter(text)
        .map(|m| {
            format!(
                "token-like text {:?}",
                &m.as_str()[..m.as_str().len().min(12)]
            )
        })
        .collect();
    problems.extend(
        email_pattern()
            .captures_iter(text)
            .filter(|caps| !fixture_domain(&caps[1]))
            .map(|caps| format!("email {}", &caps[0])),
    );
    if text.to_ascii_lowercase().contains("\"authorization\"") {
        problems.push("an authorization header".into());
    }
    problems
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn the_scrubber_leaves_nothing_the_hygiene_check_finds() {
        let raw = json!({"user": {"profile": {"email": "jane@acme.io", "real_name": "Jane Doe",
            "image_72": "https://x"}}, "text": "token xoxb-1234567890-abcdef here",
            "authed": "Bearer abcdefghijkl"});
        assert_eq!(fixture_problems(&raw.to_string()).len(), 3);
        let clean = scrub(raw);
        assert!(fixture_problems(&clean.to_string()).is_empty(), "{clean}");
        assert_eq!(
            clean["user"]["profile"]["real_name"],
            scrub(json!({"real_name": "Jane Doe"}))["real_name"]
        );
        let email = clean["user"]["profile"]["email"].as_str().unwrap();
        assert!(email.ends_with("@example.com"));
        assert_eq!(
            scrub(json!("jane@acme.io")),
            json!(email),
            "the same email scrubs the same"
        );
    }

    #[test]
    fn replay_answers_in_order_and_ignores_the_token() {
        let exchange = |status| Exchange {
            method: "GET".into(),
            url: "https://a.example.com/m".into(),
            query: [("cursor".to_string(), "c1".to_string())].into(),
            status,
            retry_after: None,
            body: json!({}),
        };
        let mut recording = Recording::new(0.0, vec![exchange(429), exchange(200)]);
        let query = [
            ("cursor", "c1".to_string()),
            ("token", "secret".to_string()),
        ];
        let url = "https://a.example.com/m";
        assert_eq!(recording.answer("GET", url, &query).unwrap().status, 429);
        assert_eq!(recording.answer("GET", url, &query).unwrap().status, 200);
        assert_eq!(recording.answer("GET", url, &query).unwrap().status, 200);
        assert!(recording.answer("GET", url, &[]).is_none());
    }
}
