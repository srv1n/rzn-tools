---
title: "Connectors"
subject: connectors
keywords: [providers, adapters, sources, features, tools]
part_of: overview
describes: [rzn_tools_core/src/connectors, rzn_tools_core/Cargo.toml, rzn_tools_core/src/lib.rs, rzn_tools_core/src/http.rs, rzn_tools_core/src/source_http, rzn_tools_core/src/item/kit.rs, rzn_tools_core/tests/connector_conformance.rs, scripts/new_connector.sh]
status: canonical
created: 2026-08-23
last_verified: 2026-12-03 @ working-tree
read_when: "You need the current connector catalog."
skip_when: "You need exact tool arguments. Use the live schema."
---

# Connectors

A connector adapts one provider or local source. Its name is its public namespace.

```bash
rzn-tools connectors
rzn-tools tools <connector> --output json
rzn-tools call <connector> <tool> --args '<json-object>'
```

The registry in [`rzn_tools_core/src/lib.rs`](../../rzn_tools_core/src/lib.rs) is the name authority. The connector modules are the behavior authority.

## List pages and dates

Every `rzn.items/v2` page says how it ended (backend `source-acquisition-standard`; types in
[`item.rs`](../../rzn_tools_core/src/item.rs)):

- `stop_reason` is on every page. `continue` carries a non-empty `next_cursor`, and nothing else
  does. `exhausted` means the declared listing ended; an exhausted `feed` still says nothing about
  removal. `limit` (a cap on the total, or a local page bound), `budget`, `auth`, `challenge` and
  `error` are partial coverage.
- An `error` page carries `error`: `class` (`transient`, `rate_limited`, `permanent`),
  `retry_after_s` when the source supplied one, optional `code` and `message`.
- `items_page_from_value` refuses a page with no `stop_reason` or a contradictory one. `Walk`
  (`rzn_tools_core/src/item/kit.rs`) follows a listing and ends it partial on a refused page, a repeated cursor (any
  cycle length), a listing mode that changes, or its page bound. Only an `exhausted` `full`
  walk is complete.
- Page size is not a total cap: a small page continues, a total cap ends with `limit`.
- `published_at` is set only for an exact time. A relative label stays in
  `fields.published_label` with `fields.published_label_observed_at`; unknown stays absent.
- MCP `structuredContent`, CLI JSON output and the library structs carry the same payload.

### YouTube, Hacker News and RSS

Each has a `describe` tool (`rzn.describe/v2`) whose `list_tool` and `get_tool` are callable with
`output_format: item_v2`.

- **YouTube** (`list`, `get`): a playlist or a channel's uploads is a `full` listing; a date
  filter makes it a `feed`. `page_size` is videos per call and never a cap: a full page returns
  `next_cursor`, passed back as `cursor`, until `stop_reason` is `exhausted`. `limit` caps the
  whole walk and ends it `limit`. A repeated continuation token ends the walk `error`
  (`cursor_cycle`), 500 native pages end it `limit`, a sign-in, consent or bot-check page ends it
  `challenge`, and a failed read ends it `error` with what was read (`youtube_data_unparsable`
  for a page that asks for nothing and cannot be read). The cursor holds the scope, a position and
  marks of the tokens followed, never keys, and is refused for another channel or playlist.
  Listing entries keep YouTube's relative time as a label. `get` answers per key: the item;
  `gone` only when YouTube says the video no longer exists; a typed failure otherwise. A video
  with no captions yet fails `transient` `captions_unavailable` and stays owed; captions that YouTube lists but sends
  empty fail `transient` `empty_transcript`. YouTube's "Sign in
  to confirm you're not a bot" fails `rate_limited` `bot_check`, for the video or for its captions:
  the check is on the address that asks, so the video stays owed and is read later. Private,
  regional and age blocks are `permanent` failures, not deletions.
- **Hacker News** (`list_threads`, `get_thread`): one kind, `thread`, key
  `hackernews:item:<story id>`, listing `feed`. A listing entry carries the comment count as
  `marker` (`comments:<n>`) and `counts.comments`. It is a change hint only: a changed count
  means read again, an equal count never proves the text is unchanged. A new reply never changes
  the key. Only the `top` feed ends `exhausted`; the other feeds and over-deep searches end
  `limit`. `get_thread` answers `gone` only for a story the official API marks deleted or dead;
  an ambiguous 404 is `transient` and an unknown id is `permanent` `not_found`.
- **RSS** (`list_entries`, `get_entry`): one kind, `entry`, listing `feed`, change types created
  and edited only. A feed cannot show removal: an entry that rolls off yields nothing, and
  `get_entry` answers a rolled-off key as failed `not_in_feed_window`, never `gone`. Listing pages
  carry whole items (shape `document`: the entry body inline as `document.content_base64`, no
  blocks), so no second read is needed. Key: `rss:entry:<base64url GUID or Atom id>`,
  else `rss:link:<base64url link>`, else `rss:hash:<hash of title, authors, published date>`;
  never position, fetch time or feed order. `published_at` comes only from a real published
  date. `marker` is the entry's own `updated` and is absent when the feed gives none (an RSS 2.0
  channel `lastBuildDate` is ignored). The cursor is `{url, query, offset}`, never a list of ids.
- A failed list call in `item_v2` mode is an `error` page: 429 is `rate_limited` with
  `retry_after_s` from `Retry-After`, 408, 5xx and transport failures are `transient`, other
  4xx are `permanent`.

### Recheck intervals

A listing marker is a hint: some changes do not move it. `describe` therefore gives every kind a
`recheck_interval_s`, the longest an item should go without a read while its listing shows no change.
The index picks the moment; a kind that leaves the field out gets the index's default. The value is
short where the marker misses edits and long where it shows them:

| Kind | Interval | What the listing misses, and the cost of a re-read |
| --- | --- | --- |
| `hackernews` `thread` | 1 day | The comment count misses an edited comment or title, and one comment deleted with one added. One request per thread. |
| `rss` `entry` | 1 day | An RSS 2.0 entry has no marker, so a correction shows only in the content. Listings carry whole entries: one request rechecks the feed. |
| `web` `page` | 1 day | Everything: `lastmod` is only a date hint. The re-read sends the last validators, so an unchanged page is a 304. |
| `discord` `thread` | 1 day | Every edit, the starter message's included, and a renamed thread. About four requests per thread, at 300 a minute. |
| `slack` `thread` | 7 days | An edited reply. At least one request per thread at 50 a minute, so 10,000 threads take 3.3 hours of the quota. |
| `slack` and `discord` `channel_day` | 30 days | Only a removed file, a renamed author or a reaction: the marker counts the messages and names the latest edit. |
| `localfs` `file` | 30 days | A rewrite that keeps both size and modified time. The recheck hashes the file. |
| `youtube` `video` | 30 days | A new title or regenerated captions. The kind declares no `edited`, so a video with its transcript is not read again for either; the value bounds the wait for captions still owed. |

The other connectors have no `describe`, so they have no interval. Conformance C1 fails a described
kind without one.

### Full-list intervals

A delta shows only recent changes. A kind that declares `delta` therefore gives it a
`full_list_interval_s`: the longest a source should go on deltas alone before a listing without
`since`. The index picks the moment; kinds that share a list tool are due at the shortest value, and
a missing field means the index's default.

| Connector | Interval | What a delta misses, and the cost of a full listing |
| --- | --- | --- |
| `slack` | 7 days | A reply to a thread more than 7 days old, an emptied day, and the older history of a channel the app just joined. One request per 200 messages at 50 a minute: a million messages take 100 minutes of the quota. |
| `discord` | 7 days | A deleted thread, an emptied day, and the older history of a channel the bot just gained. One request per 100 messages at 300 a minute: a million messages take 33 minutes. |

The other described connectors have no delta: every listing starts from the beginning. The listing
still decides what an absence means: see [what Slack and Discord prove](#what-slack-and-discord-prove).
Conformance C1 fails a delta kind without the interval.

## Kit connectors

A source connector is a thin mapping on the connector kit (backend
`docs/plans/source-network/connector-kit-spec.md`):

- `describe` declares per kind `shape`, `auth`, `delta` (`deletes`, `full_list_interval_s`),
  `recheck_interval_s`, `rate` and `acl`; a list page may carry
  `mode: delta`, `removed` and, on its last page, `state`; an item may carry `acl` (the source's
  own users and groups, or `unreadable`). All optional (`rzn_tools_core/src/item/kit.rs`).
- Every request goes through `SourceHttp` (`rzn_tools_core/src/source_http/`): paced per host and
  credential, a token per call, one honoured `Retry-After` of at most 30 s, otherwise typed
  `rate_limited`, `auth_failed`, `gone`, `permanent` or `transient`. A connector never sleeps or
  retries.
- What the source refuses during a list is a page, not a tool error: `auth` for a refused login,
  `error` with `class`, `code` and `retry_after_s` for a rate limit or an outage (`failed_page`). A
  part of the scope that cannot be read goes into `Unread` (`rzn_tools_core/src/source_http/mod.rs`):
  the rest is still listed, the walk ends `limit`, or `error` when nothing was readable, and no
  delta `state` is given. A bad cursor or a missing argument stays an invalid-parameters error.
- Fixtures: `tests/fixtures/<name>/<scenario>/http.json`, recorded with `RZN_RECORD=<dir>` and
  scrubbed of tokens, emails and names; `tests/connector_conformance.rs` replays them and runs
  checks C1 to C9. `RZN_BLESS=1` rewrites the golden items.
- `rzn_tools_core/tests/connector_live.rs` runs list, get, batch and delta on a real test account
  (`--ignored`, tokens from the environment). Where Slack and Discord fall short of the standard:
  [gaps, 23 Dec 2026](slack-discord-acquisition-gaps-20261223.md).
- `make new-connector NAME=<name> SHAPE=<shape> PROVIDER=<provider>` writes the scaffold.
- A connector with a `describe` tool that is not a kit connector (YouTube, Hacker News, RSS, web,
  localfs) has a `described!` line in the same file: C1, the page rules of C2, C5, C6, C7 and C9
  run on the real connector and its item fixtures, with no network. A new `describe` tool without
  a line fails `every_described_family_is_registered`.
- To check an installed binary against a checkout:
  `RZN_CLI_BIN=$(command -v rzn-tools) make test CARGO_ARGS="-p rzn_tools_core --features youtube,hackernews,rss --test connector_conformance -- --ignored"`.
  It fails when the binary's `describe` differs from the build's for any family.

### What Slack and Discord prove

Neither says what the app may no longer see, so absence and `gone` need proof:

- **List.** A walk of everything the app can see is a `feed`: absence means nothing. A walk is `full`
  only when it names its `channels` and all are found; on Discord the bot also needs Manage Threads
  in them, because without it only the private threads it is in are visible (then it is a `feed`).
- **Partial.** A named channel that is not there, a channel that refuses the read, archived threads
  with no way on, Slack history hidden by a free plan and a channel list past 50 pages end the walk
  `limit`. No `state` is given, so the next listing starts from the same place until the permission
  is fixed or the scope names other channels.
- **Get.** `gone` means the place answered and the item is not in it. Failed, never `gone`: Slack
  `channel_not_found`, `not_in_channel` and `history_hidden`; Discord `guild_not_found`,
  `channel_unsupported`, a channel without Read Message History, `message_content_hidden` and a 404
  without Discord's own code for an unknown channel or message.
- **Delta.** Slack names a `removed` key only once its message is seen to be missing from history: a
  deleted root that has replies keeps its thread. A full walk names none. Discord names none.
- **Broken answers.** A success without its list (`malformed_answer`, `transient`), more messages with
  no cursor and a read that stops at its page bound before it finds anything (`read_cut_short`) are
  never read as empty (`listed` and `cut_short` in `rzn_tools_core/src/source_http/mod.rs`).
- **Free Slack plan.** Messages are hidden after 90 days, so the day that line passes through shrinks.
  A get of it fails `history_hidden`, and the longer day read before stays.
- **Message Content intent.** Without it Discord blanks every text. A blank message makes the source
  read `/applications/@me`; if the app lacks the intent, list and get fail `message_content_hidden`.
- **Archives.** Archived Slack channels the app is still in are read. Archived private Discord threads
  are read: all of them for a moderator, else the bot's own.

## Build sets

- The CLI default build uses `default-connectors`.
- `server-full` enables the portable server set.
- `all-connectors` adds Telegram and macOS connectors.
- `desktop-full` adds browser-profile import.
- `discord` is in the server set (the backend's connector kit source).

## Public web and social data

| Name | Scope | Main risk or limit |
| --- | --- | --- |
| `youtube` | Video, playlist, channel, and transcript reads | Cookies are optional. |
| `hackernews` | Story and comment search and reads | Public data only. |
| `reddit` | Listing, search, thread, media, and user reads | OAuth is optional. |
| `wikipedia` | Search, nearby search, and page reads | Public data only. |
| `rss` | RSS and Atom feed reads | JSON Feed is not supported. |
| `web` | URL fetch and scrape; pages for an index from a URL list, sitemap, feed, a site's robots.txt sitemaps and llms.txt. One paced request per host (1 s with jitter, back-off on 429 and 5xx); a get sends the last ETag and Last-Modified and a 304 returns `not_modified`; the fetched bytes ride inline; 403, 429, bot walls and sign-in pages fail as `blocked:`, an empty script shell is marked `shell` (a page with under 50 words outside links is still a page when links of at least 8 words, outside navigation, banners, sidebars and footers, bring it to 50; only then do its links count in its change hash); an `item_v2` get answers a failed page under `failed` with a retryable code: `login_required`, `bot_check`, `gone` (404 or 410), `rate_limited`, `http_<status>` or `unreachable`. | Caller headers and cookies can expose private data. |
| `weather` | wttr.in weather reads | Forecast length is one to three days. |
| `x` | Official X API reads and writes | Auth and provider access levels apply. |
| `linkedin` | Identity, post, token, and raw API operations | An imported token is required. |
| `slack` | Channel, message, file, and user reads; as a source, `describe`, `list` (threads and channel days, delta with `since`), `get` and `principals` (private-channel members with their emails) | The connector does not send messages. Fixtures are hand-built until a test workspace is recorded. |
| `discord` | Server, channel and message reads and message send; as a source, `describe`, `list` (threads and channel days over the `after` snowflake, delta with `since`), `get` and `principals` (roles that channel permissions name, with their members) | A bot token (`Authorization: Bot`) with View Channels, Read Message History and the Message Content and Server Members intents. Reads go through `SourceHttp`; items carry the channel's permissions as `acl`. Fixtures are hand-built until a test server is recorded. |
| `telegram` | Login, dialog, message, search, and send | Login state stays in the process. |
| `whatsapp` | Local WuzAPI sidecar and message operations | The sidecar is unofficial. |

YouTube transcript reads first use the watch page's caption tracks. If tracks are missing, or
come back empty or fail, the connector asks the visionOS player with the page's visitor id, then
tries `yt-dlp` from `PATH`. A watch page refused by the bot check gets the same visionOS try when
it holds a visitor id ([evidence](youtube-bot-check-20261224.md)). That player gives no dates, so
unless the refused page holds one the item has no `published_at`: the field is absent, never null,
a guess or the time of the read, and the rest of the item is the same. A reader that needs a date takes it
from another source. All paths prefer manual English captions, then generated English, then another
available language. The fallback prefers yt-dlp's `en-orig` track over an
auto-translated `en` track, which YouTube may rate-limit. The `-orig` alias is
removed from the reported language code. The fallback reads JSON3 captions and
ignores user yt-dlp configuration. HTTP requests have a 20-second timeout; yt-dlp has a 30-second
process timeout and bounded retries. Metadata can still be returned with
`transcript_unavailable_reason` when captions cannot be fetched.

`list` and `get` accept an optional `max_requests` cap on outgoing HTTP requests for the call.
Every request takes one from a shared counter before it is sent: channel handle resolution, list
pages, continuations, empty-page retries, the watch page, the visionOS player, captions, and each
redirect hop. When `max_requests` is set, the `yt-dlp` fallback is disabled because its requests
cannot be counted. At the limit the call stops, returns what it already has, sets
`request_limit_reached` and `requests_used`, and never reports an unfetched item as `gone` (`list`
ends with `stop_reason: "budget"`; `item_v2` `get` returns a batch with `failed[key].code =
"request_limit"`). Without `max_requests`, behavior and output fields are unchanged.

Keep the optional fallback current with its package manager, for example
`brew upgrade yt-dlp`. YouTube extraction also needs yt-dlp's EJS scripts and a
[supported JavaScript runtime](https://github.com/yt-dlp/yt-dlp/wiki/EJS).
Deno and Node are enabled in the fallback; Python installations can install the
scripts with
`python3 -m pip install -U 'yt-dlp[default]'`.

## Research and search

| Name | Scope | Main risk or limit |
| --- | --- | --- |
| `arxiv` | Paper search and get | Public feed. |
| `pubmed` | Article search and get | Public HTML can change. |
| `biorxiv` | Recent, date, and DOI reads | Public API. |
| `semantic-scholar` | Paper graph search and reads | Provider rate limits apply. |
| `google-scholar` | HTML paper search | CAPTCHA can block requests. |
| `scihub` | OpenAlex and optional Unpaywall lookup | It does not bypass a paywall. |
| `openai-search` | OpenAI web search | API key required. |
| `anthropic-search` | Anthropic web search | API key required. |
| `gemini-search` | Gemini grounded search | API key required. |
| `perplexity-search` | Perplexity search | API key required. |
| `xai-search` | xAI web and X search | API key required. |
| `exa` | Search, contents, similar, answer, and research | API key required. |
| `firecrawl-search` | Web, image, and news search | API key required. |
| `serper-search` | Google result search | API key required. |
| `serpapi-search` | Search-engine results | API key required. |
| `tavily-search` | Web search and domain filters | API key required. |
| `parallel-search` | Search and monitor operations | Monitor create and cancel change remote state. |

## Work, cloud, and mail

| Name | Scope | Write behavior |
| --- | --- | --- |
| `github` | Issues, pull requests, code, repositories, and files | Read-only provider calls. |
| `atlassian` | Jira issue and Confluence page reads | Read-only provider calls. |
| `microsoft-graph` | Outlook mail and calendar | Can create drafts, send mail, and add attachments. |
| `google-drive` | File list, read, export, download, and upload | Upload changes Drive. `auth_poll` answers a `status`: `granted`, `pending`, `slow_down`, `denied` or `expired`; so does `microsoft-graph`. |
| `google-gmail` | Message and thread reads | Read-only provider calls. |
| `google-calendar` | Event reads and writes | Can create, update, delete, watch, and stop. |
| `google-people` | Connection and person reads | Read-only provider calls. |
| `google-search-console` | Analytics, sitemap, and inspection | Sitemap tools change provider state. |
| `bing-webmaster-tools` | Webmaster and IndexNow operations | Several tools submit or change remote data. |
| `caldav` | Calendar reads and writes | Create, update, and delete are live. |
| `imap` | Mail reads, drafts, move, delete, and flags | Delete can expunge messages. |
| `smtp` | Connection test and send | Send is live unless `dry_run` is true. |

## Stores, ads, and markets

| Name | Scope | Write behavior |
| --- | --- | --- |
| `app-store` | Public app search, lookup, and reviews | Read-only. |
| `app-store-connect` | Apps, analytics, sales, and finance | Report-request creation changes remote state. |
| `apple-search-ads` | Apple Search Ads API v5 campaigns and reports | Campaign creation is live. |
| `play-store` | Public app page reads | Read-only. |
| `polymarket` | Public market, event, price, trade, and comment reads | Read-only. Scans are bounded. |
| `kalshi` | Public market, event, series, trade, and order-book reads | Read-only. Scans are bounded. |

Apple Search Ads uses the provider path `/api/v5`. This is an Apple API identifier.

## Local and macOS data

| Name | Scope | Main risk or limit |
| --- | --- | --- |
| `localfs` | File list, metadata, extraction, structure, section, and search; as a source, `describe`, `list` and `get` (`rzn.item/v2`, one `file` document item per file, full listing) | No root allowlist or path sandbox. The item key is the path below the `path` folder (`/` separators, Unicode NFC, case kept); the version is the SHA-256 of the bytes (`document.sha256`); the folder location is never in a key. Hidden files are listed, symlinks followed. |
| `macos` | Scripts, Shortcuts, clipboard, notification, and Finder | Commands can change local state. |
| `spotlight` | Metadata search and reads | macOS only. |
| `apple-mail` | Mail reads, draft, and send | macOS permission required. |
| `apple-contacts` | Contact reads | macOS permission required. |
| `apple-messages` | Chat reads, send, and local recipient aliases | Full Disk Access can be required. |
| `apple-notes` | Note reads and writes | macOS permission required. |
| `apple-reminders` | Reminder reads and writes | Create, update, and complete change local data. |

These Apple connectors use macOS permissions. They do not use an API key. There is no Apple Calendar connector.

## Proxies

Any connector that reaches the internet over reqwest sends all of its traffic through a proxy
when its auth details hold `proxy_url`: `http://`, `https://`, `socks5://` or `socks5h://`,
optionally with `user:pass@`. The host sets it, for example from a connection's proxy
profile; a connection may hold only `{"proxy_url": "..."}`. YouTube passes it to yt-dlp as
`--proxy`. If the proxy cannot be reached the call fails; it never falls back to a direct
connection. An invalid value fails with `invalid_params`, and errors name only the proxy's
scheme and host, never its credentials.

[`rzn_tools_core/src/http.rs`](../../rzn_tools_core/src/http.rs) builds every reqwest client
and owns the shared `proxy_url` field. A test there fails on a client built anywhere else.
Exempt: `whatsapp`, which talks to its local WuzAPI bridge. Connectors whose provider SDK has
its own HTTP stack do not use the proxy yet: `github` (octocrab calls), `microsoft` (Graph SDK
calls), the `google-*` connectors, `telegram`, `imap` and `smtp`.

## Change a connector

1. Change its module under `rzn_tools_core/src/connectors/`. Build reqwest clients with
   `crate::http::HttpClient` (stored) or `Egress::client` (one-off), and call
   `HttpClient::apply_auth` in `set_auth_details`.
2. Update its Cargo feature.
3. Update `build_registry_enabled_only`.
4. Update resolver rules when URL handling changes.
5. Add one focused test with mocked provider data.
6. Update this page when public scope changes.
7. Set every `rzn.item/v2` item's `audience`: `.public()` for what the author showed to everyone,
   `Audience::Restricted` for direct messages, private groups, connections-only posts and personal
   data. An item that does not say is restricted, and a shared index refuses it. CalDAV
   items are restricted; every other connector's are public. A kit source (Slack, Discord) sets an
   `acl` instead, and its items are never public.

Do not add a second name for the same connector or tool.
