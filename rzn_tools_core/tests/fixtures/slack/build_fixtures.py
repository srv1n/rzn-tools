#!/usr/bin/env python3
"""Writes the Slack conformance fixtures (connector-kit spec 6.1).

HAND-BUILT: every response below is written from Slack's documented response shapes
(docs.slack.dev/reference/methods/<method>), not recorded from a workspace. Replace them with
`RZN_RECORD=<dir>` recordings once a test workspace exists (Tusker gate for the Slack app).
`message_deleted` in history is an assumption: Slack documents it as an Events API subtype;
whether `conversations.history` ever returns it must be checked against a real recording.

Run from this directory: python3 build_fixtures.py
"""
import json
import os

TEAM = "T0FIXTURE"
API = "https://slack.com/api/"
NOTE = ("hand-built from Slack's documented response shapes, not recorded; "
        "replace with an RZN_RECORD recording from a test workspace")

GENERAL = {"id": "C01GENERAL", "name": "general", "is_channel": True, "is_private": False,
           "is_member": True, "is_archived": False}
SECRET = {"id": "C02PRIVATE", "name": "secret-proj", "is_channel": True, "is_private": True,
          "is_member": True, "is_archived": False}
RANDOM = {"id": "C03RANDOM", "name": "random", "is_channel": True, "is_private": False,
          "is_member": False, "is_archived": False}
UNKNOWN = {"id": "C04SHARED", "name": "partner-shared", "is_member": True, "is_ext_shared": True}


def ex(method, query, body, status=200, retry_after=None):
    e = {"method": "GET", "url": API + method, "query": query, "status": status, "body": body}
    if retry_after is not None:
        e["retry_after"] = retry_after
    return e


def ok(**body):
    return {"ok": True, **body}


def msg(ts, user, text, **extra):
    return {"type": "message", "ts": ts, "user": user, "text": text, **extra}


def auth():
    return ex("auth.test", {}, ok(url="https://fixture.slack.com/", team="Fixture", user="rzn",
                                  team_id=TEAM, user_id="U00RZNBOT", bot_id="B00RZN"))


def conv_list(channels, types="public_channel,private_channel", archived=True):
    return ex("conversations.list", {"types": types, "exclude_archived": str(not archived).lower(), "limit": "200"},
              ok(channels=channels, response_metadata={"next_cursor": ""}))


def history(channel, messages, cursor=None, next_cursor="", oldest=None):
    q = {"channel": channel, "limit": "200"}
    if cursor:
        q["cursor"] = cursor
    if oldest:
        q["oldest"] = oldest
    return ex("conversations.history", q,
              ok(messages=messages, has_more=bool(next_cursor),
                 response_metadata={"next_cursor": next_cursor}))


def day_history(channel, day_start, messages):
    q = {"channel": channel, "oldest": f"{day_start}.000000",
         "latest": f"{day_start + 86399}.999999", "inclusive": "true", "limit": "200"}
    return ex("conversations.history", q, ok(messages=messages, has_more=False,
                                             response_metadata={"next_cursor": ""}))


def replies(channel, ts, messages):
    return ex("conversations.replies", {"channel": channel, "ts": ts, "limit": "200"},
              ok(messages=messages, has_more=False, response_metadata={"next_cursor": ""}))


def info(channel):
    return ex("conversations.info", {"channel": channel["id"]}, ok(channel=channel))


def write(name, recorded_at, exchanges):
    os.makedirs(name, exist_ok=True)
    rec = {"recorded_at": recorded_at, "hand_built": True, "note": NOTE, "exchanges": exchanges}
    with open(os.path.join(name, "http.json"), "w") as f:
        f.write(json.dumps(rec, indent=2) + "\n")


DEC01, DEC02, DEC03 = 1764547200, 1764633600, 1764720000

# The workspace on 3 Dec 2025 00:00 UTC.
G5 = msg("1764680000.000100", "U01ALICE", "standup notes for <@U02BOB>")
G4 = msg("1764650000.000100", "U02BOB", "Who owns the deploy on Friday?",
         thread_ts="1764650000.000100", reply_count=2, latest_reply="1764651000.000100",
         reply_users=["U01ALICE", "U02BOB"])
G4_R1 = msg("1764650500.000100", "U01ALICE", "I do. Runbook is <https://wiki.example.com/deploy|here>.",
            thread_ts="1764650000.000100", parent_user_id="U02BOB")
G4_R2 = msg("1764651000.000100", "U02BOB", "thanks <@U01ALICE>", thread_ts="1764650000.000100",
            parent_user_id="U02BOB", reactions=[{"name": "+1", "users": ["U01ALICE"], "count": 1}])
G3 = msg("1764640000.000100", "U02BOB", "morning")
G2 = msg("1764600000.000100", "U01ALICE", "lunch at noon?", edited={"user": "U01ALICE", "ts": "1764600100.000000"})
G1 = {"type": "message", "subtype": "channel_join", "ts": "1764560000.000100", "user": "U02BOB",
      "text": "<@U02BOB> has joined the channel"}
S2 = msg("1764690000.000100", "U01ALICE", "Budget draft attached",
         thread_ts="1764690000.000100", reply_count=1, latest_reply="1764690500.000100",
         files=[{"id": "F01BUDGET", "name": "budget.xlsx", "title": "budget.xlsx"}])
S2_R1 = msg("1764690500.000100", "U03CAROL", "looks good", thread_ts="1764690000.000100")
S1 = msg("1764610000.000100", "U03CAROL", "kickoff tomorrow")

GENERAL_P1 = history("C01GENERAL", [G5, G4], next_cursor="bmV4dF90czoxNzY0NjQwMDAw")
GENERAL_P2 = history("C01GENERAL", [G3, G2, G1], cursor="bmV4dF90czoxNzY0NjQwMDAw")
SECRET_P1 = history("C02PRIVATE", [S2, S1])

write("full", float(DEC03), [
    auth(), conv_list([GENERAL, SECRET, RANDOM]), GENERAL_P1, GENERAL_P2, SECRET_P1,
    info(GENERAL), info(SECRET),
    replies("C01GENERAL", G4["ts"], [G4, G4_R1, G4_R2]),
    day_history("C01GENERAL", DEC02, [G5, G4, G3]),
    day_history("C01GENERAL", DEC01, [G2, G1]),
    replies("C02PRIVATE", S2["ts"], [S2, S2_R1]),
    day_history("C02PRIVATE", DEC01, [S1]),
])

# 4 Dec 00:00: one new message (a new day), one new reply (the thread's marker moves) and the
# secret thread deleted.
G6 = msg("1764750000.000100", "U03CAROL", "new message")
G4_NOW = dict(G4, reply_count=3, latest_reply="1764760000.000100")
DELETED = {"type": "message", "subtype": "message_deleted", "hidden": True,
           "ts": "1764761000.000100", "deleted_ts": S2["ts"], "channel": "C02PRIVATE"}
OLDEST = "1764028800.000000"  # (since - 7 days), cut to UTC midnight
write("delta", float(DEC03 + 86400), [
    auth(), conv_list([GENERAL, SECRET, RANDOM]),
    history("C01GENERAL", [G6, G5, G4_NOW, G3, G2, G1], oldest=OLDEST),
    history("C02PRIVATE", [DELETED, S1], oldest=OLDEST),
    info(SECRET),
    replies("C02PRIVATE", S2["ts"], None) | {"body": {"ok": False, "error": "thread_not_found"}},
    # The channel is readable at that place and the root is not there: deleted, not hidden.
    ex("conversations.history", {"channel": "C02PRIVATE", "latest": S2["ts"], "inclusive": "true", "limit": "1"},
       ok(messages=[S1], has_more=False)),
])

# Permissions changed, content did not: #general made private, #secret-proj made public, and a
# Slack Connect channel whose listing says nothing about visibility.
write("acl_after", float(DEC03), [
    auth(),
    conv_list([dict(GENERAL, is_private=True), dict(SECRET, is_private=False), RANDOM, UNKNOWN]),
    GENERAL_P1, GENERAL_P2, SECRET_P1,
    history("C04SHARED", [msg("1764700000.000100", "U01ALICE", "hello partners")]),
])


def members(channel, ids):
    return ex("conversations.members", {"channel": channel, "limit": "200"},
              ok(members=ids, response_metadata={"next_cursor": ""}))


def user(uid, email, name, **extra):
    profile = {"real_name": name, "display_name": name}
    if email:
        profile["email"] = email
    return ex("users.info", {"user": uid}, ok(user={"id": uid, "team_id": TEAM, "name": name.lower(),
                                                     "deleted": False, "is_bot": False, **extra,
                                                     "profile": profile}))


PRIVATE_TYPES = "private_channel"
write("principals_before", float(DEC03), [
    auth(), conv_list([SECRET], PRIVATE_TYPES, archived=False),
    members("C02PRIVATE", ["U01ALICE", "U03CAROL"]),
    user("U01ALICE", "alice@example.com", "Alice"),
    user("U03CAROL", "carol@example.com", "Carol"),
])
# Dan and Eve joined (widened) and share one email (ambiguous: neither keeps it); Carol left
# (narrowed); a bot member is no reader.
write("principals_after", float(DEC03 + 86400), [
    auth(), conv_list([SECRET], PRIVATE_TYPES, archived=False),
    members("C02PRIVATE", ["U01ALICE", "U04DAN", "U05EVE", "U09BOT"]),
    user("U01ALICE", "alice@example.com", "Alice"),
    user("U04DAN", "shared@example.com", "Dan"),
    user("U05EVE", "shared@example.com", "Eve"),
    user("U09BOT", None, "Bot", is_bot=True),
])

write("rate", float(DEC03), [
    ex("conversations.info", {"channel": "C01GENERAL"}, {"ok": False, "error": "ratelimited"},
       status=429, retry_after=45),
])

key = lambda ch, kind, rest: f"slack:{TEAM}:{ch}:{kind}:{rest}"
scenario = {
    "hand_built": True,
    "note": NOTE,
    "full": {"dir": "full", "list_args": {}, "keys": [
        key("C01GENERAL", "thread", G4["ts"]), key("C01GENERAL", "day", "2025-12-02"),
        key("C01GENERAL", "day", "2025-12-01"), key("C02PRIVATE", "thread", S2["ts"]),
        key("C02PRIVATE", "day", "2025-12-01")]},
    "delta": {"dir": "delta", "list_args": {}, "expect": {
        "created": [key("C01GENERAL", "day", "2025-12-03")],
        "edited": [key("C01GENERAL", "thread", G4["ts"])],
        "removed": [key("C02PRIVATE", "thread", S2["ts"])]}},
    "gone": {"dir": "delta", "keys": [key("C02PRIVATE", "thread", S2["ts"])]},
    "acl": {"after": "acl_after",
            "widened": [key("C02PRIVATE", "thread", S2["ts"]), key("C02PRIVATE", "day", "2025-12-01")],
            "narrowed": [key("C01GENERAL", "thread", G4["ts"]), key("C01GENERAL", "day", "2025-12-02"),
                         key("C01GENERAL", "day", "2025-12-01")],
            "unreadable": [key("C04SHARED", "day", "2025-12-02")]},
    "principals": {"before": "principals_before", "after": "principals_after", "list_args": {},
                   "group": f"slack:{TEAM}:group:C02PRIVATE",
                   "added": ["U04DAN", "U05EVE"], "dropped": ["U03CAROL"],
                   "no_email": ["U04DAN", "U05EVE"]},
    "rate": {"dir": "rate", "get": key("C01GENERAL", "thread", G4["ts"]), "retry_after_s": 45},
}
with open("scenario.json", "w") as f:
    f.write(json.dumps(scenario, indent=2) + "\n")
