#!/usr/bin/env python3
"""Writes the Discord conformance fixtures (connector-kit spec 6.1).

HAND-BUILT: every response below is written from Discord's documented response shapes
(docs.discord.com/developers/resources/{message,channel,guild}), not recorded from a server.
Replace them with `RZN_RECORD=<dir>` recordings once a test server exists (Tusker gate).
Assumptions a real recording must confirm: a message that started a thread carries a `thread`
object in GET /channels/{id}/messages; `after` returns the page of messages nearest the id
(newest first within the page); Discord reports no deletions (nothing is `removed`).

Run from this directory: python3 build_fixtures.py   (then RZN_BLESS=1 to write the golden items)
"""
import json
import os

API = "https://discord.com/api/v10"
NOTE = ("hand-built from Discord's documented response shapes, not recorded; "
        "replace with an RZN_RECORD recording from a test server")
EPOCH = 1420070400000

G = "900000000000000001"          # guild; also the @everyone role id
GENERAL = "900000000000000011"
SECRET = "900000000000000012"
PARTNER = "900000000000000013"
MODS = "900000000000000021"       # a role
VIEW, HISTORY = 1 << 10, 1 << 16
READ = VIEW | HISTORY


def sf(unix_s, seq=0):
    return str(((int(unix_s * 1000) - EPOCH) << 22) | seq)


def iso(unix_s):
    import datetime
    return datetime.datetime.fromtimestamp(unix_s, datetime.timezone.utc).strftime("%Y-%m-%dT%H:%M:%S.000000+00:00")


def ex(path, query, body, status=200, retry_after=None):
    e = {"method": "GET", "url": API + path, "query": query, "status": status, "body": body}
    if retry_after is not None:
        e["retry_after"] = retry_after
    return e


def user(uid, name, **extra):
    return {"id": uid, "username": name, "global_name": name.title(), **extra}


ALICE, BOB, CAROL = user("1001", "alice"), user("1002", "bob"), user("1003", "carol")


def msg(unix_s, author, text, **extra):
    return {"id": sf(unix_s), "type": 0, "content": text, "timestamp": iso(unix_s), "edited_timestamp": None,
            "author": author, "mentions": [], "attachments": [], **extra}


def roles(everyone=READ):
    return ex(f"/guilds/{G}/roles", {}, [
        {"id": G, "name": "@everyone", "permissions": str(everyone)},
        {"id": MODS, "name": "mods", "permissions": "0"}])


def ow(i, kind, allow=0, deny=0):
    return {"id": i, "type": kind, "allow": str(allow), "deny": str(deny)}


PUBLIC = []
RESTRICTED = [ow(G, 0, 0, VIEW), ow(MODS, 0, VIEW), ow("1077", 1, VIEW)]
DENIED = [ow("900000000000000099", 0, 0, VIEW)]


def chan(i, name, overwrites, kind=0):
    return {"id": i, "type": kind, "guild_id": G, "name": name, "permission_overwrites": overwrites}


VOICE = {"id": "900000000000000090", "type": 2, "guild_id": G, "name": "Lounge", "permission_overwrites": []}


def channels(general=PUBLIC, secret=RESTRICTED, partner=None):
    rows = [chan(GENERAL, "general", general), chan(SECRET, "secret-proj", secret), VOICE]
    if partner is not None:
        rows.append(chan(PARTNER, "partner-shared", partner))
    return ex(f"/guilds/{G}/channels", {}, rows)


def thread(root, parent, name, count, last, archived=False, kind=11):
    return {"id": root, "type": kind, "guild_id": G, "parent_id": parent, "name": name, "owner_id": "1002",
            "message_count": count, "total_message_sent": count + 1, "last_message_id": last,
            "thread_metadata": {"archived": archived, "auto_archive_duration": 1440,
                                "archive_timestamp": iso(1764650000), "locked": False}}


def history(channel, messages, after="0"):
    return ex(f"/channels/{channel}/messages", {"limit": "100", "after": after},
              sorted(messages, key=lambda m: -int(m["id"])))


def active(threads):
    return ex(f"/guilds/{G}/threads/active", {}, {"threads": threads, "members": []})


def archived(channel, threads=()):
    return ex(f"/channels/{channel}/threads/archived/public", {"limit": "100"},
              {"threads": list(threads), "members": [], "has_more": False})


def private(channel, moderator):
    # Every archived private thread for a moderator; else a 403, and only the bot's own.
    route = f"/channels/{channel}/threads/archived/private"
    if moderator:
        return [ex(route, {"limit": "100"}, {"threads": [], "members": [], "has_more": False})]
    return [ex(route, {"limit": "100"}, {"message": "Missing Permissions", "code": 50013}, status=403),
            ex(f"/channels/{channel}/users/@me/threads/archived/private", {"limit": "100"},
               {"threads": [], "members": [], "has_more": False})]


def write(name, recorded_at, exchanges):
    os.makedirs(name, exist_ok=True)
    rec = {"recorded_at": recorded_at, "hand_built": True, "note": NOTE, "exchanges": exchanges}
    with open(os.path.join(name, "http.json"), "w") as f:
        f.write(json.dumps(rec, indent=2) + "\n")


DEC01, DEC02, DEC03 = 1764547200, 1764633600, 1764720000

# #general: a thread started from a message (G4), a reply chain in the day, a join notice.
G5 = msg(1764680000, BOB, "standup notes for <@1001>", mentions=[ALICE])
G4 = msg(1764650000, BOB, "Who owns the deploy on Friday?")
G4["thread"] = {"id": G4["id"], "type": 11}
G3 = msg(1764640000, BOB, "morning")
G2 = msg(1764600000, ALICE, "lunch at noon?", edited_timestamp=iso(1764600100))
G2B = msg(1764600500, BOB, "yes", type=19, message_reference={"message_id": G2["id"], "channel_id": GENERAL})
G1 = msg(1764560000, BOB, "", type=7)
R1 = msg(1764650500, ALICE, "I do. Runbook is https://wiki.example.com/deploy", type=19,
         message_reference={"message_id": G4["id"], "channel_id": GENERAL})
R2 = msg(1764651000, BOB, "thanks <@1001>", type=19, mentions=[ALICE],
         message_reference={"message_id": R1["id"], "channel_id": GENERAL}, reactions=[{"count": 1, "emoji": {"name": "+1"}}])
T1 = thread(G4["id"], GENERAL, "Deploy on Friday", 2, R2["id"])
# #secret-proj: a thread whose root carries a file, plus a message in the day.
S2 = msg(1764690000, ALICE, "Budget draft attached",
         attachments=[{"id": "800000000000000001", "filename": "budget.xlsx", "size": 10}])
S2["thread"] = {"id": S2["id"], "type": 11}
S2R = msg(1764690500, CAROL, "looks good", type=19, message_reference={"message_id": S2["id"], "channel_id": SECRET})
S1 = msg(1764610000, CAROL, "kickoff tomorrow")
T2 = thread(S2["id"], SECRET, "Budget", 1, S2R["id"])

GENERAL_HISTORY = [G5, G4, G3, G2, G2B, G1]
SECRET_HISTORY = [S2, S1]


def list_run(roles_ex, channels_ex, threads, general_hist, secret_hist, partner_hist=None, after="0"):
    out = [roles_ex, channels_ex, active(threads),
           archived(GENERAL), *private(GENERAL, True), history(GENERAL, general_hist, after),
           archived(SECRET), *private(SECRET, False), history(SECRET, secret_hist, after)]
    if partner_hist is not None:
        out += [archived(PARTNER), *private(PARTNER, False), history(PARTNER, partner_hist, after)]
    return out


def gets(channel_rows, extra):
    return channel_rows + extra


general_info = ex(f"/channels/{GENERAL}", {}, chan(GENERAL, "general", PUBLIC))
secret_info = ex(f"/channels/{SECRET}", {}, chan(SECRET, "secret-proj", RESTRICTED))
get_exchanges = [
    ex(f"/channels/{G4['id']}", {}, T1), general_info,
    ex(f"/channels/{G4['id']}/messages", {"limit": "100", "after": "0"}, [R2, R1]),
    ex(f"/channels/{GENERAL}/messages/{G4['id']}", {}, G4),
    ex(f"/channels/{S2['id']}", {}, T2), secret_info,
    ex(f"/channels/{S2['id']}/messages", {"limit": "100", "after": "0"}, [S2R]),
    ex(f"/channels/{SECRET}/messages/{S2['id']}", {}, S2),
    history(GENERAL, [G5, G4, G3], str(int(sf(DEC02)) - 1)),
    history(GENERAL, [G2, G2B, G1], str(int(sf(DEC01)) - 1)),
    history(SECRET, [S1], str(int(sf(DEC01)) - 1)),
]

write("full", float(DEC03), list_run(roles(), channels(), [T1, T2], GENERAL_HISTORY, SECRET_HISTORY) + get_exchanges)

# 4 Dec 00:00: a new message (a new day), a new reply (the thread's marker moves) and the secret
# thread deleted. Discord says nothing about the deletion: the thread is only gone.
G6 = msg(1764750000, CAROL, "new message")
R3 = msg(1764760000, ALICE, "also Monday", type=19, message_reference={"message_id": R2["id"], "channel_id": GENERAL})
T1_NOW = thread(G4["id"], GENERAL, "Deploy on Friday", 3, R3["id"])
OLDEST = str(int(sf(1764028800)))   # (since - 7 days), cut to UTC midnight
gone = {"message": "Unknown Channel", "code": 10003}
write("delta", float(DEC03 + 86400),
      list_run(roles(), channels(), [T1_NOW], [G6] + GENERAL_HISTORY, [S1], after=OLDEST) + [
          roles(), ex(f"/channels/{S2['id']}", {}, gone, status=404)])

# Permissions changed, content did not: #general made restricted, #secret-proj open to everyone,
# and a channel whose overwrites deny a role (unreadable).
P1 = msg(1764700000, ALICE, "hello partners")
write("acl_after", float(DEC03),
      list_run(roles(), channels(general=RESTRICTED, secret=PUBLIC, partner=DENIED), [T1, T2],
               GENERAL_HISTORY, SECRET_HISTORY, [P1]))


def members(rows):
    return ex(f"/guilds/{G}/members", {"limit": "1000", "after": "0"}, rows)


def member(u, held, **extra):
    return {"user": {**u, **extra}, "nick": None, "roles": held, "joined_at": iso(1700000000)}


U77, U78 = user("1077", "dana"), user("1078", "erin")
U79, U80, U81 = user("1079", "frank"), user("1080", "gina"), user("1081", "robot")


def principals_run(rows):
    return [roles(), channels(), members(rows)]


write("principals_before", float(DEC03), principals_run([
    member(ALICE, []), member(U77, [MODS]), member(U78, [MODS])]))
# Frank and Gina joined mods (widened); Erin left it (narrowed); a bot holds it and is no reader.
write("principals_after", float(DEC03 + 86400), principals_run([
    member(ALICE, []), member(U77, [MODS]), member(U79, [MODS]), member(U80, [MODS]),
    member(U81, [MODS], bot=True)]))

write("rate", float(DEC03), [roles() | {"status": 429, "retry_after": 45,
                                         "body": {"message": "You are being rate limited.", "retry_after": 45.0, "global": False}}])

key = lambda *p: "discord:" + ":".join(p)
scenario = {
    "hand_built": True,
    "note": NOTE,
    "full": {"dir": "full", "list_args": {"guild_id": G}, "keys": [
        key(G, "thread", G4["id"]), key(G, GENERAL, "day", "2025-12-02"), key(G, GENERAL, "day", "2025-12-01"),
        key(G, "thread", S2["id"]), key(G, SECRET, "day", "2025-12-01")]},
    "delta": {"dir": "delta", "list_args": {"guild_id": G}, "expect": {
        "created": [key(G, GENERAL, "day", "2025-12-03")],
        "edited": [key(G, "thread", G4["id"])],
        "removed": []}},
    "gone": {"dir": "delta", "keys": [key(G, "thread", S2["id"])]},
    "acl": {"after": "acl_after",
            "widened": [key(G, "thread", S2["id"]), key(G, SECRET, "day", "2025-12-01")],
            "narrowed": [key(G, "thread", G4["id"]), key(G, GENERAL, "day", "2025-12-02"),
                         key(G, GENERAL, "day", "2025-12-01")],
            "unreadable": [key(G, PARTNER, "day", "2025-12-02")]},
    "principals": {"before": "principals_before", "after": "principals_after",
                   "list_args": {"guild_id": G}, "group": key(G, "group", MODS),
                   "added": ["1079", "1080"], "dropped": ["1078"], "no_email": ["1079", "1080"]},
    "rate": {"dir": "rate", "get": key(G, "thread", G4["id"]), "retry_after_s": 45},
}
with open("scenario.json", "w") as f:
    f.write(json.dumps(scenario, indent=2) + "\n")
