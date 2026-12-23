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
verdict: "Not met, and not yet run on an account: none exists. In replay both report a complete listing after losing access, and both fail a list without a typed page."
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

## Slack

| Call | The standard asks | Observed | Seen by | Result |
| --- | --- | --- | --- | --- |
| list | Lost access is not a deletion | A channel the app was removed from is left out, and the full walk still ends `exhausted` and complete. Removed from every channel: complete with 0 items. An archived channel is left out by the same query. | replay; archived: read | **Gap** |
| list | A bound or missing history ends partial | Slack's `is_limited` (a free workspace past its message limit) is ignored: the walk ends complete without the older messages. | replay | **Gap** |
| list | A reached local bound ends partial | The channel list stops at 50 pages and the walk still ends complete. | replay | **Gap** |
| list | A failure is a page: `auth`, or `error` with class and `retry_after_s` | No credential and a 429 are tool errors; the class and wait are only words in the message. | live, no account (credential); replay (429) | **Gap** |
| list | A repeated cursor stops the walk | A repeated Slack cursor is wrapped in a new one each time, so the walk ends only at its page bound (partial, so nothing is lost). | replay | **Gap** |
| list | Takes a page size | `limit` is in the schema and ignored: 1 returned 3 items. | replay | **Gap** |
| list | `next_cursor` only on `continue`; a full walk ends `exhausted` | As asked, 3 pages, no key twice. | replay | Met |
| get | An ambiguous "not found" is not a deletion | `channel_not_found` answers `gone` for every key of the channel. Slack documents it only as an invalid channel value. | replay | **Gap** |
| get | An item with its read revision, or a typed failure, per key | 5 of 5 whole items at the listed marker; no credential is a `permanent` `auth_failed` key. | replay; live, no account | Met |
| batch | Per key, at most the declared 20 | Same items as single gets; a malformed key fails alone; 21 keys are refused. | replay | Met |
| delta | Removed keys are authoritative | `describe` declares deletes, but they rest on `message_deleted` appearing in channel history, which Slack documents only as an event. For a deleted message outside a thread the key named is a thread that was never listed. | replay; read | **Gap** |
| delta | What changed since the state | A reply to a thread whose root is over 7 days old is not listed. An edited reply moves no marker, so no listing shows it. | read | **Gap** |
| delta | Feed pages in delta mode; state only at the end | As asked; one created, one edited and one removed key found. | replay | Met |

## Discord

| Call | The standard asks | Observed | Seen by | Result |
| --- | --- | --- | --- | --- |
| list | An unreadable part leaves a partial listing | One channel that answers 403 fails the whole server's listing. The test server is meant to hold such a channel. | replay | **Gap** |
| list | Lost access is not a deletion | Without the Message Content intent every text is empty: the walk ends complete with 0 items. Without Read Message History, Discord documents an empty answer, with the same end. | replay; history: read | **Gap** |
| list | A full walk names everything in scope | A private thread is listed while active and missing once archived (only public archives are read), and both walks end complete. | replay | **Gap** |
| list | A failure is a page: `auth`, or `error` with class and `retry_after_s` | No credential and a 429 are tool errors; the class and wait are only words in the message. | live, no account (credential); replay (429) | **Gap** |
| list | A missing end stops partial | `has_more` with no thread to resume from ends complete. | replay | **Gap** |
| list | Takes a page size | `limit` is in the schema and ignored: 1 returned 3 items. | replay | **Gap** |
| list | `next_cursor` only on `continue`; a full walk ends `exhausted` | As asked, 5 pages, no key twice. | replay | Met |
| get | An ambiguous 404 is not a deletion | A 404 for the server itself answers `gone` for every key asked. | replay | **Gap** |
| get | An item with its read revision, or a typed failure, per key | 5 of 5 whole items at the listed marker. | replay | Met |
| batch | Per key, at most the declared 20 | Same items as single gets; a malformed key fails alone; 21 keys are refused. | replay | Met |
| delta | What changed since the state | No edit inside a thread moves its marker (message count and last message id), so no listing shows it. | read | **Gap** |
| delta | Removed keys only when the source reports them | Declares none, and names none. A deleted thread or an emptied day shows only in a full walk. | replay | Met |
| delta | Feed pages in delta mode; state only at the end | As asked; one created and one edited key found. | replay | Met |

## What the backend adds

Read at backend `8c49f6509`, not run:

- Both connectors leave some changes to a weekly full listing, and the sync has none: once a delta
  state is committed it is passed every time. The one later full walk follows a state that no longer
  fits (a restore, a changed scope), and it infers no removals. So a deleted Discord thread and a late
  reply to an old Slack thread are never seen.
- For the same reason the walks above that wrongly end complete delete nothing through this sync today.
  They would the day a repeated full walk may infer removals.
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

What only the account can settle: whether Slack history ever carries `message_deleted`; what each
provider answers for a channel or server the bot has left; whether Discord lists channels the bot
cannot view; and the page order `after` gives.

<!-- docs-check: ignore-path e2e/scripts/load-env.sh -->
