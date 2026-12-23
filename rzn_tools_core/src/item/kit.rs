//! Connector-kit additions to `rzn.item/v2` (backend `docs/plans/source-network/connector-kit-spec.md`
//! sections 2-4). Every field that uses these is optional, so a connector that says nothing reads
//! as before.

use super::{ItemsPage, Listing, StopReason};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::collections::HashSet;

/// A promise about an item's structure; the platform picks the parse step from it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Shape {
    /// One file or page: a `document` leg.
    Document,
    /// A thread, or a flat channel window: blocks with ids, parents, authors and dates.
    Conversation,
    /// One ticket: a `post` root plus comments, the record's facts in `fields`.
    Record,
    /// One mail thread: one `message` block per mail.
    MailThread,
    /// One video or episode: `transcript` blocks with a time range.
    Transcript,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum AuthKind {
    /// The host hands an OAuth access token per call; `provider` names the adapter.
    Oauth,
    /// A static token (a bot token, an API key).
    Token,
    /// No credentials.
    Public,
}

/// How a kind is authorized. The connector never stores or refreshes a token.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct AuthHint {
    pub kind: AuthKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub scopes: Vec<String>,
}

/// The kind's list tool takes `since` and answers delta pages.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct DeltaHint {
    /// Delta pages name removed keys (`removed`).
    pub deletes: bool,
    /// Seconds a source may go on deltas alone; then it is due a listing without `since`, which
    /// finds what no delta shows. Kinds that share a list tool are due at the shortest. The
    /// platform picks the moment; absent means the platform's default. The listing itself says
    /// whether a missing key was deleted (`full`, ended `exhausted`) or only not seen.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub full_list_interval_s: Option<u64>,
}

/// The pace the source allows, per connection.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct RateHint {
    pub requests_per_minute: u32,
    pub concurrency: u32,
}

/// Where the source's permissions live.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum AclScope {
    /// Public, or the connecting user's own.
    None,
    /// Each item has its own list.
    Item,
    /// The item's container (a channel, a space) decides; items carry the container's list.
    Container,
}

/// A list page's mode: absent is an ordinary listing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum PageMode {
    /// Only what changed since the call's `since`; absence means nothing, `removed` names deletes.
    Delta,
}

/// The error text a list tool answers when its `since` has expired: the caller lists in full.
pub const LIST_RESET: &str = "reset";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum PrincipalKind {
    User,
    Group,
    Everyone,
    EveryoneInternal,
    SiteGroup,
}

/// A user or group of the source's own directory.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct Principal {
    pub kind: PrincipalKind,
    /// The source's id for it.
    pub id: String,
    /// The directory the id belongs to (an Entra tenant, a Slack team).
    pub directory: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub email: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display: Option<String>,
}

/// Who may read an item at the source. Either `principals` or `unreadable`: the platform maps
/// principals to readers and narrows an unreadable item to the index owner. Never widens.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize, JsonSchema)]
pub struct Acl {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub principals: Vec<Principal>,
    /// The container the list comes from (a channel, a folder).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inherited_from: Option<String>,
    /// Why the permissions could not be read.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unreadable: Option<String>,
}

impl Acl {
    pub fn of(principals: Vec<Principal>) -> Self {
        Self {
            principals,
            ..Self::default()
        }
    }

    pub fn unreadable(reason: impl Into<String>) -> Self {
        Self {
            unreadable: Some(reason.into()),
            ..Self::default()
        }
    }

    pub fn check(&self) -> Result<(), String> {
        match (self.principals.is_empty(), &self.unreadable) {
            (false, Some(_)) => Err("acl has principals and unreadable, not both".into()),
            (true, None) => Err("acl names no principal and no unreadable reason".into()),
            _ => Ok(()),
        }
    }
}

/// Follows one listing across its pages and says how it ended. It refuses a page that breaks
/// the page rules, a cursor seen before (any cycle, not only an immediate repeat), a listing
/// mode that changes mid-walk and more pages than the caller's bound. Each of those ends the
/// walk partial: only a clean `exhausted` page of a `full` listing gives `complete`.
#[derive(Debug)]
pub struct Walk {
    seen: HashSet<String>,
    pages: usize,
    max_pages: usize,
    listing: Option<Listing>,
}

/// What to do after a page.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WalkStep {
    /// Call again with this cursor.
    Next(String),
    Done(WalkEnd),
}

/// How a walk ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WalkEnd {
    pub stop_reason: StopReason,
    /// Every key in scope was named: a `full` listing that reached `exhausted` with no
    /// problem. Absence from a complete walk is the only absence that means anything.
    pub complete: bool,
    /// Why the walk was cut short when the pages themselves were at fault.
    pub problem: Option<String>,
}

impl WalkEnd {
    fn partial(stop_reason: StopReason, problem: impl Into<String>) -> WalkStep {
        WalkStep::Done(WalkEnd {
            stop_reason,
            complete: false,
            problem: Some(problem.into()),
        })
    }
}

impl Walk {
    /// `max_pages` is the local bound; reaching it ends the walk with `limit`.
    pub fn new(max_pages: usize) -> Self {
        Self {
            seen: HashSet::new(),
            pages: 0,
            max_pages: max_pages.max(1),
            listing: None,
        }
    }

    pub fn accept(&mut self, page: &ItemsPage) -> WalkStep {
        self.pages += 1;
        if let Err(problem) = page.check() {
            return WalkEnd::partial(StopReason::Error, problem);
        }
        match self.listing {
            Some(listing) if listing != page.listing => {
                return WalkEnd::partial(StopReason::Error, "the listing mode changed mid-walk")
            }
            _ => self.listing = Some(page.listing),
        }
        match (&page.next_cursor, page.stop_reason) {
            (Some(cursor), StopReason::Continue) => {
                if !self.seen.insert(cursor.clone()) {
                    return WalkEnd::partial(StopReason::Error, "the listing repeated a cursor");
                }
                if self.pages >= self.max_pages {
                    return WalkEnd::partial(
                        StopReason::Limit,
                        format!("stopped after {} pages", self.pages),
                    );
                }
                WalkStep::Next(cursor.clone())
            }
            (_, stop_reason) => WalkStep::Done(WalkEnd {
                stop_reason,
                complete: stop_reason == StopReason::Exhausted && page.listing == Listing::Full,
                problem: None,
            }),
        }
    }
}
