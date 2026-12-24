---
title: "YouTube captions and the bot check"
subject: youtube-bot-check-20261224
kind: evidence
keywords: [youtube, captions, bot check, visitor id, player client, yt-dlp, po token]
part_of: connectors
describes: [rzn_tools_core/src/connectors/youtube]
status: final
created: 2026-12-24
date: 2026-12-24
question: "Which YouTube player call still gives captions from the home address, and what makes the bot check refuse one?"
verdict: "The Android player's captions now come back empty. The visionOS player gives captions when the call carries the watch page's visitor id, and is refused as a bot without it. In the one read made while the watch page was refused, it was refused too."
read_when: "Changing how the YouTube connector gets captions, or YouTube refuses reads again."
skip_when: "You need the connector's tools and arguments; read connectors."
---

# YouTube captions and the bot check, 24 Dec 2026

Tried from Sarav's Mac on the home address, 06:54 to 06:57 IST, on the gate playlist's two videos
(`zrMYIhmuXEo`, `gm3parYIMqA`). No sign-in and no account cookies. Both videos behaved the same.

| Call | Player says | Captions |
|---|---|---|
| Watch page (the connector's first try) | OK, 1 track | empty body |
| Android player 20.10.38 (its second try) | OK, 1 track | empty body |
| yt-dlp 2026.12.12, defaults (`tv_samsung`, `visionos`) | OK | 1,996 and 4,804 events |
| visionOS player, no visitor id, IPv4 and IPv6 | "Sign in to confirm you're not a bot" | none |
| visionOS player, the watch page's visitor id | OK, 1 track | 1,996 and 4,804 events |
| The same, plus the page's cookies | OK, 1 track | 1,996 and 4,804 events |

- So two faults look alike from outside: the Android captions came back empty while no bot
  check was in force, and a visionOS call without a visitor id is refused. The connector sends no visitor id on its player call.
- **Not shown:** that this works while the watch page itself is refused, as the gate server saw until
  06:11 the same day. YouTube was serving the page during these calls.
- yt-dlp made `tv_samsung` and `visionos` its defaults and dropped `web` (its commits `6859de80` on
  23 Nov and `7912b5ff` on 6 Dec). Its maintainer says PO tokens usually do not clear the bot check
  (yt-dlp issue 18294, 20 Dec).
- FreeTube 0.26.1 (11 Dec) fixed failed playback (403), not the bot check: it stops using the player
  answer inside the page, and mints a valid PO token before asking for another.
- yt-dlp's notes say the visionOS player does not serve "made for kids" videos.
- **Through the connector, after the change** (TSK-T-0004), same address, 07:58 IST, one `youtube get`
  each, no yt-dlp installed: 998 and 2,401 caption segments, with publish dates. YouTube served the
  watch page both times, so the refused-page case is still shown only against a test server.
- **Later the same day:** at 15:05 IST the backend's server, on `55d622e9` and through the home address, was
  refused both videos by the watch page and then by the visionOS player (backend SRC-T-0139). At
  19:29 a direct read from the Mac was served both, with the same segment counts and dates. The reads are hours apart, so
  whether the hour or the server's way of calling caused the refusal is open. A server read and a
  direct read within minutes of each other would tell. Parked in TSK-T-0004.
