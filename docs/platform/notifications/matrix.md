---
title: "Matrix"
description: "Ever One notifications to Matrix."
sidebar_position: 18
---

Posts each notice to a Matrix room, as formatted text.

## Set it up

Create a bot account on your homeserver, invite it to the room, and get its access token. Then, under **Team → Notifications → Channels**, **Add channel** of kind **Matrix** (`matrix`), and a rule that sends to it. **Test** sends a sample notice.

## Fields

| Field | Required | Secret | |
|---|---|---|---|
| `homeserver` | yes |  | The homeserver's client API URL. |
| `room_id` | yes |  | The room's id (`!abc:example.org`). |
| `access_token` | yes | yes | The bot account's access token. |

A secret is sealed when saved and shown only masked; leave it empty when editing to keep it.

From the CLI: `ever-one notifications channels add matrix "<name>" --config -` reads the fields as JSON from standard input.
