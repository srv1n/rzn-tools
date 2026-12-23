---
title: "Slack and Discord against the acquisition standard"
subject: slack-discord-acquisition-gaps-20261223
kind: evidence
keywords: [slack, discord, acquisition, delta, batch, deletion, live check, gaps]
part_of: connectors
describes: [rzn_tools_core/src/connectors/slack, rzn_tools_core/src/connectors/discord, rzn_tools_core/tests/connector_live.rs]
status: final
created: 2026-12-23
date: 2026-12-23
question: "How do the Slack and Discord sources list, get, batch and delta against the backend's source-acquisition-standard?"
verdict: "In replay, false deletions, false complete walks and untyped list failures are fixed on both; missed edits, late Slack replies and page size remain. Not yet run on an account: none exists."
read_when: "Changing the Slack or Discord source, or running either against its test account."
skip_when: "You need the contract itself; read source-acquisition-standard in the backend."
---

# Slack and Discord against the acquisition standard, 23 Dec 2026

**Nothing here was seen on a real account.** The test workspace and server do not exist yet (backend
gates SRC-G-0003 and SRC-G-0004), and the end-to-end env file names no Slack or Discord credential.
Each row says how it was seen:

- **live, no account:** the installed `rzn-tools` 0.2.19 called the real API with no credential.
- **replay:** the connector answered from the hand-built fixtures, or from a response written to the
  provider's documented shape for this check.
- **read:** from the code and the provider's documentation only.

The tables record what c05240a did. Rows marked **Fixed** were closed the same day (TAC-T-0008 and
TAC-T-0009, then TAC-T-0013 and TAC-T-0014); each fix has a replay test that fails when the old behaviour is put back, and the current
rules are in [connectors](connectors.md#what-slack-and-discord-prove).

## Slack

| Call | The standard asks | Observed | Seen by | Result |
| --- | --- | --- | --- | --- |
| list | Lost access is not a deletion | A channel the app was removed from is left out, and the full walk still ends `exhausted` and complete. Removed from every channel: complete with 0 items. An archived channel is left out by the same query. | replay; archived: read | **Fixed** |
| list | A bound or missing history ends partial | Slack's `is_limited` (a free workspace past its message limit) is ignored: the walk ends complete without the older messages. | replay | **Fixed** |
| list | A reached local bound ends partial | The channel list stops at 50 pages and the walk still ends complete. | replay | **Fixed** |
| list | A failure is a page: `auth`, or `error` with class and `retry_after_s` | No credential and a 429 are tool errors; the class and wait are only words in the message. | live, no account (credential); replay (429) | **Fixed** |
| list | A repeated cursor stops the walk | A repeated Slack cursor is wrapped in a new one each time, so the walk ends only at its page bound (partial, so nothing is lost). | replay | **Gap** |
| list | Takes a page size | `limit` is in the schema and ignored: 1 returned 3 items. | replay | **Gap** |
| list | `next_cursor` only on `continue`; a full walk ends `exhausted` | As asked, 3 pages, no key twice. | replay | Met |
| get | An ambiguous "not found" is not a deletion | `channel_not_found` answers `gone` for every key of the channel. Slack documents it only as an invalid channel value. | replay | **Fixed** |
| get | An item with its read revision, or a typed failure, per key | 5 of 5 whole items at the listed marker; no credential is a `permanent` `auth_failed` key. | replay; live, no account | Met |
| batch | Per key, at most the declared 20 | Same items as single gets; a malformed key fails alone; 21 keys are refused. | replay | Met |
| delta | Removed keys are authoritative | `describe` declares deletes, but they rest on `message_deleted` appearing in channel history, which Slack documents only as an event. For a deleted message outside a thread the key named is a thread that was never listed. | replay; read | **Gap** |
| delta | What changed since the state | A reply to a thread whose root is over 7 days old is not listed. An edited reply moves no marker, so no listing shows it. | read | **Gap** |
| delta | Feed pages in delta mode; state only at the end | As asked; one created, one edited and one removed key found. | replay | Met |

## Discord

| Call | The standard asks | Observed | Seen by | Result |
| --- | --- | --- | --- | --- |
| list | An unreadable part leaves a partial listing | One channel that answers 403 fails the whole server's listing. The test server is meant to hold such a channel. | replay | **Fixed** |
| list | Lost access is not a deletion | Without the Message Content intent every text is empty: the walk ends complete with 0 items. Without Read Message History, Discord documents an empty answer, with the same end. | replay; history: read | **Fixed** |
| list | A full walk names everything in scope | A private thread is listed while active and missing once archived (only public archives are read), and both walks end complete. | replay | **Fixed** |
| list | A failure is a page: `auth`, or `error` with class and `retry_after_s` | No credential and a 429 are tool errors; the class and wait are only words in the message. | live, no account (credential); replay (429) | **Fixed** |
| list | A missing end stops partial | `has_more` with no thread to resume from ends complete. | replay | **Fixed** |
| list | Takes a page size | `limit` is in the schema and ignored: 1 returned 3 items. | replay | **Gap** |
| list | `next_cursor` only on `continue`; a full walk ends `exhausted` | As asked, 5 pages, no key twice. | replay | Met |
| get | An ambiguous 404 is not a deletion | A 404 for the server itself answers `gone` for every key asked. | replay | **Fixed** |
| get | An item with its read revision, or a typed failure, per key | 5 of 5 whole items at the listed marker. | replay | Met |
| batch | Per key, at most the declared 20 | Same items as single gets; a malformed key fails alone; 21 keys are refused. | replay | Met |
| delta | What changed since the state | No edit inside a thread moves its marker (message count and last message id), so no listing shows it. | read | **Gap** |
| delta | Removed keys only when the source reports them | Declares none, and names none. A deleted thread or an emptied day shows only in a full walk. | replay | Met |
| delta | Feed pages in delta mode; state only at the end | As asked; one created and one edited key found. | replay | Met |

## Found while fixing

- **A deleted item was not proven either.** An empty read also answered `gone`: a Slack day hidden by a
  free plan, a Discord channel without Read Message History, a day of blanked texts, a Slack HTTP 404.
  All are typed failures now.
- **Discord leaves out channels the bot cannot view** ("omits any channel your bot doesn't have
  permission to view", Get Guild Channels), so a walk of a whole server can never prove an absence.
- **A thread reopened while its channel's archive was being read** was in neither listing. A full walk
  now reads the active threads again at the end.
- **A second reading of the delete paths** (TAC-T-0013, TAC-T-0014) found these, all in replay and all
  fixed: a Slack `message_deleted` named the thread as removed although a deleted root keeps its
  replies; in a full walk the same event made a page the platform refuses; a success without its
  `messages`, `channels` or `threads` read as empty, so a named walk ended complete and a get answered
  `gone`; Slack's `has_more` without a cursor ended complete; any 404 on the way to Discord, and a
  channel of a kind the source does not read, answered `gone`; and a re-read of the day a free Slack
  plan is hiding replaced the longer stored one.
- **The refused login, live.** On 23 Dec 2026 a build of this change listed both providers' real API
  with no credential: both pages stopped `auth`.

Still open: the rows marked **Gap** (none of them deletes anything wrongly in replay); Slack
`principals` cuts a channel's members at 50 pages without saying so, and leaves out archived private
channels, so what is listed from one has no readers; and on a free Slack plan the day the 90-day line
passes through is not indexed when a source first reads it.

## What the backend adds

Read at backend `8c49f6509`, not run:

- Both connectors leave some changes to a weekly full listing, and the sync has none: once a delta
  state is committed it is passed every time. The one later full walk follows a state that no longer
  fits (a restore, a changed scope), and it infers no removals. So a deleted Discord thread and a late
  reply to an old Slack thread are never seen.
- For the same reason the walks that wrongly ended complete deleted nothing through this sync. They
  would have once a repeated full walk may infer removals (backend SRC-T-0128).
- That walk can infer removals only from a source that names its `channels`. For any other, a recheck
  that answers `gone` is what finds a deleted thread or an emptied day.
- Rechecks skip a kind with an `acl`, so neither connector's `recheck_interval_s` has an effect yet.

## Running it on an account

`rzn_tools_core/tests/connector_live.rs` runs these checks on a real account and prints keys, counts and
verdicts, never text or names. It needs `RZN_SLACK_E2E_BOT_TOKEN`, `RZN_DISCORD_E2E_BOT_TOKEN` and
`RZN_DISCORD_E2E_GUILD_ID` in the environment, loaded by the backend's `e2e/scripts/load-env.sh`:

```bash
make test CARGO_ARGS="-p rzn_tools_core --features slack,discord --test connector_live -- --ignored --nocapture"
```

With `RZN_LIVE_STATE=<dir>` the first run writes a baseline. Post, reply, edit a reply, and delete a
message and a thread, then run again: it compares the delta with a full walk and names any text change
the marker missed.

The Discord bot needs Manage Threads for the row that expects a complete walk.

What only the account can settle: whether Slack history ever carries `message_deleted`; what each
provider answers for a channel, server or private thread the bot has left; whether an app stays a
member of an archived Slack channel; whether Slack sets `is_limited` on every read of a limited
workspace; whether Discord refuses the archived threads without Read Message History; and the page
order `after` gives.

<!-- docs-check: ignore-path e2e/scripts/load-env.sh -->
